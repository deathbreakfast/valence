//! Minimal in-memory storage engine for tests and embedded hosts.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::{PoisonError, RwLock as SyncRwLock};

use crate::semi_join::{SemiJoin, Targets};
use tokio::sync::{RwLock, RwLockReadGuard};
use valence_core::{
    BackendCapabilities, CompiledQuery, DatabaseBackend, Error, RecordId, Result, WriteOp,
};

use crate::index::{candidates_for, EqIndex};

/// Stable engine slug for router keys (`inmemory_mem:logical_name`).
pub const ENGINE_ID: &str = valence_core::KnownEngines::INMEMORY_MEM;

/// In-memory [`DatabaseBackend`] storing rows and graph edges in process memory.
///
/// # Examples
///
/// ```ignore
/// use std::sync::Arc;
/// use valence::{
///     valence_schema, Database, DatabaseFromEngine, FieldType, InMemoryBackend, Valence,
///     MEM_ENGINE_ID,
/// };
///
/// const COUNTER_DB: DatabaseFromEngine =
///     Database::from_engine("default", MEM_ENGINE_ID);
///
/// valence_schema! {
///     Counter {
///         table: "counter",
///         version: "0.1.0",
///         database: COUNTER_DB,
///         fields: [
///             id: { r#type: FieldType::String, primary_key: true, required: true },
///             value: { r#type: FieldType::Integer, required: true },
///         ],
///     }
/// }
///
/// let valence = Valence::builder()
///     .add_backend("default", Arc::new(InMemoryBackend::new()))
///     .build()
///     .expect("build");
/// assert_eq!(
///     valence
///         .backend_for_table("counter")
///         .expect("counter backend")
///         .engine_id(),
///     MEM_ENGINE_ID
/// );
/// ```
#[derive(Debug, Default)]
pub struct InMemoryBackend {
    tables: RwLock<HashMap<String, HashMap<String, serde_json::Value>>>,
    edges: RwLock<HashMap<String, HashSet<(String, String)>>>,
    /// Equality indexes per table, from [`DatabaseBackend::define_index`]. Written only
    /// while `tables` is write-locked, so the two never disagree; never held across an
    /// `.await`.
    indexes: SyncRwLock<HashMap<String, Vec<EqIndex>>>,
    /// `unique: true` fields per table, from [`DatabaseBackend::define_unique_index`].
    /// Writes check them while `tables` is write-locked; never held across an `.await`.
    unique_fields: SyncRwLock<HashMap<String, Vec<String>>>,
}

impl InMemoryBackend {
    /// Create an empty in-memory backend.
    pub fn new() -> Self {
        Self::default()
    }

    /// Rows of `table` that satisfy the compiled WHERE clause and every semi-join cut out of it.
    async fn filtered_rows(
        &self,
        table: &str,
        compiled: &CompiledQuery,
        joins: &[SemiJoin],
    ) -> Result<Vec<serde_json::Value>> {
        let mut rows = self.candidate_rows(table, compiled).await;
        rows = crate::query_filter::apply_equality_where(rows, compiled);
        for join in joins {
            let members = self.semi_join_members(table, join).await?;
            rows.retain(|row| {
                row.get("id")
                    .and_then(crate::semi_join::bare_id)
                    .is_some_and(|id| members.contains(&id))
            });
        }
        Ok(rows)
    }

    /// Bare ids of `table` rows with an edge in `join.edge_table` to one of its targets.
    fn semi_join_members<'a>(
        &'a self,
        table: &'a str,
        join: &'a SemiJoin,
    ) -> Pin<Box<dyn Future<Output = Result<HashSet<String>>> + Send + 'a>> {
        Box::pin(async move {
            let targets: Vec<RecordId> = match &join.targets {
                Targets::Record { table, id } => {
                    let id = id.rsplit(':').next().unwrap_or(id);
                    vec![RecordId::new(table.clone(), id.to_string())]
                }
                Targets::Subquery(inner) => {
                    let to_table = crate::semi_join::from_table(&inner.query_string)
                        .ok_or_else(|| Error::Internal("semi-join subquery has no FROM".into()))?;
                    let (inner_stripped, inner_joins) = crate::semi_join::split(inner)?;
                    self.filtered_rows(&to_table, &inner_stripped, &inner_joins)
                        .await?
                        .iter()
                        .filter_map(|r| r.get("id").and_then(crate::semi_join::bare_id))
                        .map(|id| RecordId::new(to_table.clone(), id))
                        .collect()
                }
            };
            let mut members = HashSet::new();
            for target in &targets {
                for from in self.get_edge_sources(target, &join.edge_table).await? {
                    if from.table() == table {
                        members.insert(from.id().to_string());
                    }
                }
            }
            Ok(members)
        })
    }

    /// Validate `content` and compute the storage id and persisted row for a create.
    fn prepare_create(
        &self,
        table: &str,
        content: serde_json::Value,
    ) -> Result<(String, serde_json::Value)> {
        if let Ok(layout) = valence_core::storage_layout::StorageLayout::from_registry_table(table)
        {
            valence_core::storage_layout::validate_write_types(&layout, &content)?;
        }
        let mut content = content;
        valence_core::ttl::prepare_create_content(table, self, &mut content)?;
        let id = storage_id_from_content(&content).unwrap_or_else(uuid_simple);
        let mut record = content;
        if let Some(obj) = record.as_object_mut() {
            let has_string_id = obj.get("id").and_then(|v| v.as_str()).is_some();
            if !has_string_id {
                obj.insert("id".into(), record_id_json(table, &id));
            }
        }
        Ok((id, record))
    }

    async fn table_records_read(
        &self,
        _table: &str,
    ) -> RwLockReadGuard<'_, HashMap<String, HashMap<String, serde_json::Value>>> {
        self.tables.read().await
    }

    /// Rows `compiled` could match: the candidates of an index the query pins, or every
    /// row of `table`. The caller still filters them.
    async fn candidate_rows(
        &self,
        table: &str,
        compiled: &CompiledQuery,
    ) -> Vec<serde_json::Value> {
        let tables = self.table_records_read(table).await;
        let Some(rows) = tables.get(table) else {
            return Vec::new();
        };
        let ids = {
            let indexes = self.indexes.read().unwrap_or_else(PoisonError::into_inner);
            indexes
                .get(table)
                .and_then(|idx| candidates_for(idx, compiled))
        };
        match ids {
            Some(ids) => ids.iter().filter_map(|id| rows.get(id).cloned()).collect(),
            None => rows.values().cloned().collect(),
        }
    }

    /// Move row `id` of `table` from `old` to `new` in every index on that table.
    /// Call with `tables` write-locked.
    fn reindex(
        &self,
        table: &str,
        id: &str,
        old: Option<&serde_json::Value>,
        new: Option<&serde_json::Value>,
    ) {
        let mut indexes = self.indexes.write().unwrap_or_else(PoisonError::into_inner);
        let Some(list) = indexes.get_mut(table) else {
            return;
        };
        for idx in list {
            if let Some(old) = old {
                idx.remove(id, old);
            }
            if let Some(new) = new {
                idx.insert(id, new);
            }
        }
    }

    /// Reject `record` (stored as `id`) when another row of `rows` already holds one of
    /// its unique field values. Null and missing values never clash, as in SQL.
    ///
    /// Callers hold the `tables` write lock, so the check and the write that follows are
    /// one step and racing duplicates can't both land.
    fn check_unique(
        &self,
        rows: Option<&HashMap<String, serde_json::Value>>,
        table: &str,
        id: &str,
        record: &serde_json::Value,
    ) -> Result<()> {
        let unique_fields = self
            .unique_fields
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        let (Some(fields), Some(rows)) = (unique_fields.get(table), rows) else {
            return Ok(());
        };
        for field in fields {
            let value = match record.get(field) {
                None | Some(serde_json::Value::Null) => continue,
                Some(value) => value,
            };
            if rows
                .iter()
                .any(|(other, row)| other != id && row.get(field) == Some(value))
            {
                return Err(Error::unique_violation(table, field));
            }
        }
        Ok(())
    }

    fn has_indexes(&self, table: &str) -> bool {
        self.indexes
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .contains_key(table)
    }
}

#[async_trait::async_trait]
impl DatabaseBackend for InMemoryBackend {
    fn engine_id(&self) -> &'static str {
        ENGINE_ID
    }

    fn capabilities(&self) -> BackendCapabilities {
        BackendCapabilities::mem()
    }

    async fn execute_compiled_query(
        &self,
        compiled: &CompiledQuery,
    ) -> Result<Vec<serde_json::Value>> {
        let (stripped, joins) = crate::semi_join::split(compiled)?;
        let compiled = &stripped;
        let q = compiled.query_string.trim();
        let upper = q.to_uppercase();
        if upper.starts_with("RETURN ") && upper.contains("OWNERSHIP_STATUS") {
            let table = compiled_param_str(compiled, "table")
                .ok_or_else(|| Error::Internal("missing table param".into()))?;
            let record_id = compiled_param_str(compiled, "record_id")
                .ok_or_else(|| Error::Internal("missing record_id param".into()))?;
            let ownership_id = compiled_param_str(compiled, "ownership_id")
                .ok_or_else(|| Error::Internal("missing ownership_id param".into()))?;
            let row = self.get_record(&table, &record_id).await?;
            let ownership_status = self
                .get_record("valence_data_ownership", &ownership_id)
                .await?
                .and_then(|r| r.get("status").cloned());
            return Ok(vec![serde_json::json!({
                "row": row,
                "ownership_status": ownership_status,
            })]);
        }

        if upper.starts_with("SELECT ") {
            if upper.contains("COUNT(") {
                if let Some(from_idx) = upper.find(" FROM ") {
                    let table = q[from_idx + 6..]
                        .split_whitespace()
                        .next()
                        .unwrap_or("")
                        .trim();
                    if !table.is_empty() {
                        let rows = self.filtered_rows(table, compiled, &joins).await?;
                        let count = i64::try_from(rows.len()).unwrap_or(i64::MAX);
                        return Ok(vec![serde_json::json!(count)]);
                    }
                }
            }

            if upper.contains("SELECT id") && !upper.contains("body") {
                if let Some(from_idx) = upper.find(" FROM ") {
                    let table = q[from_idx + 6..]
                        .split_whitespace()
                        .next()
                        .unwrap_or("")
                        .trim();
                    if !table.is_empty() {
                        let rows = {
                            let tables = self.table_records_read(table).await;
                            tables
                                .get(table)
                                .map(|m| {
                                    m.keys()
                                        .map(|id| serde_json::Value::String(id.clone()))
                                        .collect::<Vec<_>>()
                                })
                                .unwrap_or_default()
                        };
                        return Ok(rows);
                    }
                }
            }

            if upper.contains("body") {
                if let Some(from_idx) = upper.find(" FROM ") {
                    let table = q[from_idx + 6..]
                        .split_whitespace()
                        .next()
                        .unwrap_or("")
                        .trim();
                    if !table.is_empty() {
                        let mut rows = {
                            let tables = self.table_records_read(table).await;
                            tables
                                .get(table)
                                .map(|m| m.values().cloned().collect::<Vec<_>>())
                                .unwrap_or_default()
                        };
                        if let Some(limit_idx) = upper.rfind(" LIMIT ") {
                            if let Ok(limit) = q[limit_idx + 7..].trim().parse::<usize>() {
                                rows.truncate(limit);
                            }
                        }
                        return Ok(rows);
                    }
                }
            }

            if let Some(from_idx) = upper.find(" FROM ") {
                let table = q[from_idx + 6..]
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .trim();
                if !table.is_empty() {
                    let mut rows = self.filtered_rows(table, compiled, &joins).await?;
                    rows =
                        crate::query_filter::apply_order_limit_offset(rows, &compiled.query_string);
                    if upper.contains("SELECT VALUE") || upper.contains("SELECT id") {
                        // Emit bare id cells (string or RecordId object) — not
                        // `{"id": …}` wrappers — so `extract_id_from_select_value` works.
                        return Ok(rows
                            .into_iter()
                            .filter_map(|r| r.get("id").cloned())
                            .collect());
                    }
                    return Ok(rows);
                }
            }
        }
        Ok(vec![])
    }

    async fn get_record(&self, table: &str, id: &str) -> Result<Option<serde_json::Value>> {
        let tables = self.table_records_read(table).await;
        Ok(tables.get(table).and_then(|rows| rows.get(id).cloned()))
    }

    async fn create_record(
        &self,
        table: &str,
        content: serde_json::Value,
    ) -> Result<serde_json::Value> {
        let (id, record) = self.prepare_create(table, content)?;
        let mut tables = self.tables.write().await;
        self.check_unique(tables.get(table), table, &id, &record)?;
        let old = tables
            .entry(table.to_string())
            .or_default()
            .insert(id.clone(), record.clone());
        self.reindex(table, &id, old.as_ref(), Some(&record));
        drop(tables);
        Ok(record)
    }

    async fn update_record(
        &self,
        table: &str,
        id: &str,
        content: serde_json::Value,
    ) -> Result<serde_json::Value> {
        let mut tables = self.tables.write().await;
        let rows = tables
            .get_mut(table)
            .ok_or_else(|| Error::NotFound(format!("table {table}")))?;
        if !rows.contains_key(id) {
            return Err(Error::NotFound(format!("{table}:{id}")));
        }
        self.check_unique(Some(rows), table, id, &content)?;
        let old = rows.insert(id.to_string(), content.clone());
        self.reindex(table, id, old.as_ref(), Some(&content));
        drop(tables);
        Ok(content)
    }

    async fn merge_record(
        &self,
        table: &str,
        id: &str,
        patch: serde_json::Value,
    ) -> Result<serde_json::Value> {
        let mut tables = self.tables.write().await;
        let rows = tables.entry(table.to_string()).or_default();
        let before = rows.get(id).cloned();
        let mut merged = before.clone().unwrap_or_else(|| serde_json::json!({}));
        merge_patch(&mut merged, &patch);
        self.check_unique(Some(rows), table, id, &merged)?;
        rows.insert(id.to_string(), merged.clone());
        if self.has_indexes(table) {
            self.reindex(table, id, before.as_ref(), Some(&merged));
        }
        drop(tables);
        Ok(merged)
    }

    async fn compare_and_merge_record(
        &self,
        table: &str,
        id: &str,
        field: &str,
        expected: &serde_json::Value,
        patch: serde_json::Value,
    ) -> Result<serde_json::Value> {
        // Check and write under one write lock so a concurrent writer can't slip between.
        let mut tables = self.tables.write().await;
        let rows = tables
            .get_mut(table)
            .ok_or_else(|| Error::NotFound(format!("{table}:{id}")))?;
        let before = rows
            .get(id)
            .cloned()
            .ok_or_else(|| Error::NotFound(format!("{table}:{id}")))?;
        let current = before.get(field).unwrap_or(&serde_json::Value::Null);
        if current != expected {
            return Err(Error::Conflict(format!(
                "{table}:{id}: {field} changed since it was read"
            )));
        }
        let mut merged = before.clone();
        merge_patch(&mut merged, &patch);
        self.check_unique(Some(rows), table, id, &merged)?;
        rows.insert(id.to_string(), merged.clone());
        if self.has_indexes(table) {
            self.reindex(table, id, Some(&before), Some(&merged));
        }
        drop(tables);
        Ok(merged)
    }

    async fn upsert_record(
        &self,
        table: &str,
        id: &str,
        content: serde_json::Value,
    ) -> Result<serde_json::Value> {
        let mut record = content;
        if let Some(obj) = record.as_object_mut() {
            obj.insert("id".into(), record_id_json(table, id));
        }
        let mut tables = self.tables.write().await;
        self.check_unique(tables.get(table), table, id, &record)?;
        let old = tables
            .entry(table.to_string())
            .or_default()
            .insert(id.to_string(), record.clone());
        self.reindex(table, id, old.as_ref(), Some(&record));
        drop(tables);
        Ok(record)
    }

    async fn delete_record(&self, table: &str, id: &str) -> Result<()> {
        let mut tables = self.tables.write().await;
        if let Some(rows) = tables.get_mut(table) {
            if let Some(old) = rows.remove(id) {
                self.reindex(table, id, Some(&old), None);
            }
        }
        drop(tables);
        Ok(())
    }

    async fn apply_batch(&self, ops: Vec<WriteOp>) -> Result<Vec<serde_json::Value>> {
        // Validate and prepare creates before taking the lock; nothing is visible until commit.
        let mut prepared_creates = Vec::new();
        for op in &ops {
            if let WriteOp::Create { table, content } = op {
                prepared_creates.push(self.prepare_create(table, content.clone())?);
            }
        }
        let mut prepared_creates = prepared_creates.into_iter();

        let mut guard = self.tables.write().await;
        // Work on a copy of the tables the batch touches; swap in only on success.
        let mut staged: HashMap<String, HashMap<String, serde_json::Value>> = HashMap::new();
        let mut results = Vec::with_capacity(ops.len());
        for op in ops {
            let table = op.table().to_string();
            if let WriteOp::RequireCount {
                filter, at_least, ..
            } = &op
            {
                let rows = staged.get(&table).or_else(|| guard.get(&table));
                let matching = rows.map_or(0, |rows| {
                    rows.values()
                        .filter(|row| {
                            filter.iter().all(|(field, value)| {
                                row.get(field).unwrap_or(&serde_json::Value::Null) == value
                            })
                        })
                        .count()
                });
                if (matching as u64) < *at_least {
                    return Err(Error::PreconditionFailed(format!(
                        "{table}: fewer than {at_least} matching rows"
                    )));
                }
                results.push(serde_json::Value::Null);
                continue;
            }
            let rows = staged
                .entry(table.clone())
                .or_insert_with(|| guard.get(&table).cloned().unwrap_or_default());
            match op {
                WriteOp::Create { .. } => {
                    let (id, record) = prepared_creates.next().ok_or_else(|| {
                        Error::Internal("apply_batch: missing prepared create".into())
                    })?;
                    self.check_unique(Some(rows), &table, &id, &record)?;
                    rows.insert(id, record.clone());
                    results.push(record);
                }
                WriteOp::Update { id, content, .. } => {
                    if !rows.contains_key(&id) {
                        return Err(Error::NotFound(format!("{table}:{id}")));
                    }
                    self.check_unique(Some(rows), &table, &id, &content)?;
                    rows.insert(id, content.clone());
                    results.push(content);
                }
                WriteOp::Merge { id, patch, .. } => {
                    let mut merged = rows
                        .get(&id)
                        .cloned()
                        .unwrap_or_else(|| serde_json::json!({}));
                    merge_patch(&mut merged, &patch);
                    self.check_unique(Some(rows), &table, &id, &merged)?;
                    rows.insert(id, merged.clone());
                    results.push(merged);
                }
                WriteOp::Upsert {
                    id, mut content, ..
                } => {
                    if let Some(obj) = content.as_object_mut() {
                        obj.insert("id".into(), record_id_json(&table, &id));
                    }
                    self.check_unique(Some(rows), &table, &id, &content)?;
                    rows.insert(id, content.clone());
                    results.push(content);
                }
                WriteOp::Delete { id, .. } => {
                    rows.remove(&id);
                    results.push(serde_json::Value::Null);
                }
                WriteOp::CompareAndMerge {
                    id,
                    field,
                    expected,
                    patch,
                    ..
                } => {
                    let mut merged = rows
                        .get(&id)
                        .cloned()
                        .ok_or_else(|| Error::NotFound(format!("{table}:{id}")))?;
                    if merged.get(&field).unwrap_or(&serde_json::Value::Null) != &expected {
                        return Err(Error::Conflict(format!(
                            "{table}:{id}: {field} changed since it was read"
                        )));
                    }
                    merge_patch(&mut merged, &patch);
                    self.check_unique(Some(rows), &table, &id, &merged)?;
                    rows.insert(id, merged.clone());
                    results.push(merged);
                }
                WriteOp::RequireCount { .. } => {
                    return Err(Error::Internal(
                        "apply_batch: RequireCount reached the write arm".into(),
                    ));
                }
            }
        }
        for (table, rows) in staged {
            if self.has_indexes(&table) {
                let old_rows = guard.get(&table);
                if let Some(old_rows) = old_rows {
                    for (id, old) in old_rows {
                        self.reindex(&table, id, Some(old), rows.get(id));
                    }
                }
                for (id, new) in &rows {
                    if old_rows.is_none_or(|old| !old.contains_key(id)) {
                        self.reindex(&table, id, None, Some(new));
                    }
                }
            }
            guard.insert(table, rows);
        }
        drop(guard);
        Ok(results)
    }

    async fn relate_edge(&self, from: &RecordId, edge_table: &str, to: &RecordId) -> Result<()> {
        let key = edge_key(edge_table, from);
        self.edges
            .write()
            .await
            .entry(key)
            .or_default()
            .insert((to.table().to_string(), to.id().to_string()));
        Ok(())
    }

    async fn unrelate_edge(&self, from: &RecordId, edge_table: &str, to: &RecordId) -> Result<()> {
        let key = edge_key(edge_table, from);
        if let Some(set) = self.edges.write().await.get_mut(&key) {
            set.remove(&(to.table().to_string(), to.id().to_string()));
        }
        Ok(())
    }

    async fn get_edge_targets(&self, from: &RecordId, edge_table: &str) -> Result<Vec<RecordId>> {
        let key = edge_key(edge_table, from);
        let edges = self.edges.read().await;
        Ok(edges
            .get(&key)
            .map(|set| {
                set.iter()
                    .map(|(table, id)| RecordId::new(table.clone(), id.clone()))
                    .collect()
            })
            .unwrap_or_default())
    }

    async fn get_edge_targets_many(
        &self,
        from: &[RecordId],
        edge_table: &str,
    ) -> Result<Vec<Vec<RecordId>>> {
        let edges = self.edges.read().await;
        Ok(from
            .iter()
            .map(|source| {
                edges
                    .get(&edge_key(edge_table, source))
                    .map(|set| {
                        set.iter()
                            .map(|(table, id)| RecordId::new(table.clone(), id.clone()))
                            .collect()
                    })
                    .unwrap_or_default()
            })
            .collect())
    }

    async fn get_edge_sources(&self, to: &RecordId, edge_table: &str) -> Result<Vec<RecordId>> {
        let edges = self.edges.read().await;
        let prefix = format!("{edge_table}:");
        let mut sources = Vec::new();
        let to_key = (to.table().to_string(), to.id().to_string());
        for (key, set) in edges.iter() {
            if !key.starts_with(&prefix) || !set.contains(&to_key) {
                continue;
            }
            // key = "{edge_table}:{from_table}:{from_id}"
            let rest = &key[prefix.len()..];
            if let Some((ft, fid)) = rest.split_once(':') {
                if !ft.is_empty() && !fid.is_empty() {
                    sources.push(RecordId::new(ft, fid));
                }
            }
        }
        Ok(sources)
    }

    /// Record `field` as unique on `table`. Every later write to the table checks it under
    /// the table write lock and fails with [`Error::unique_violation`] on a duplicate,
    /// like a SQL unique index. Calling it again is a no-op; rows already stored are not
    /// checked.
    async fn define_unique_index(&self, table: &str, field: &str) -> Result<()> {
        let _tables = self.tables.write().await;
        let mut unique_fields = self
            .unique_fields
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        let fields = unique_fields.entry(table.to_string()).or_default();
        if !fields.iter().any(|f| f == field) {
            fields.push(field.to_string());
        }
        Ok(())
    }

    /// Mem has no tables to create; this only indexes the layout's `indexed` and `unique`
    /// fields, the ones queries look up by equality. Boot sync calls it through
    /// [`DatabaseBackend::sync_typed_table`].
    async fn ensure_typed_table(
        &self,
        layout: &valence_core::storage_layout::StorageLayout,
    ) -> Result<()> {
        for field in &layout.fields {
            if (field.indexed || field.unique) && !field.primary_key {
                self.define_index(&layout.table, &[field.name.as_str()])
                    .await?;
            }
        }
        Ok(())
    }

    /// Builds the index from the rows already stored, then keeps it current on every write.
    async fn define_index(&self, table: &str, fields: &[&str]) -> Result<()> {
        if fields.is_empty() {
            return Err(Error::Internal(format!(
                "define_index on {table} needs at least one field"
            )));
        }
        // Hold the table lock so no write lands between the backfill and registration.
        let tables = self.tables.write().await;
        let mut indexes = self.indexes.write().unwrap_or_else(PoisonError::into_inner);
        let list = indexes.entry(table.to_string()).or_default();
        if list.iter().any(|idx| idx.covers(fields)) {
            return Ok(());
        }
        let mut idx = EqIndex::new(fields);
        if let Some(rows) = tables.get(table) {
            for (id, row) in rows {
                idx.insert(id, row);
            }
        }
        list.push(idx);
        Ok(())
    }

    fn ttl_capability(&self) -> valence_core::ttl::BackendTtlCapability {
        valence_core::ttl::BackendTtlCapability::Deferred
    }
}

fn edge_key(edge_table: &str, from: &RecordId) -> String {
    format!("{edge_table}:{}:{}", from.table(), from.id())
}

fn compiled_param_str(compiled: &CompiledQuery, key: &str) -> Option<String> {
    compiled
        .params
        .iter()
        .find(|(k, _)| k == key)
        .and_then(|(_, v)| v.as_str().map(|s| s.to_string()))
}

/// Shallow-merge the keys of `patch` into `base`; non-object values leave `base` as is.
fn merge_patch(base: &mut serde_json::Value, patch: &serde_json::Value) {
    if let (Some(base), Some(patch_obj)) = (base.as_object_mut(), patch.as_object()) {
        for (k, v) in patch_obj {
            base.insert(k.clone(), v.clone());
        }
    }
}

fn record_id_json(table: &str, id: &str) -> serde_json::Value {
    serde_json::json!({
        "table": table,
        "id": id,
    })
}

fn storage_id_from_content(content: &serde_json::Value) -> Option<String> {
    let id_val = content.get("id")?;
    if let Some(id) = id_val.get("id").and_then(|v| v.as_str()) {
        return Some(id.to_string());
    }
    id_val.as_str().map(|s| s.to_string())
}

fn uuid_simple() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    format!("mem-{nanos}")
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use super::*;

    #[tokio::test]
    async fn crud_round_trip() {
        let backend = InMemoryBackend::new();
        let created = backend
            .create_record("user", serde_json::json!({"name": "Ada"}))
            .await
            .unwrap();
        let id = storage_id_from_content(&created).expect("record id");
        let fetched = backend.get_record("user", &id).await.unwrap().unwrap();
        assert_eq!(fetched["name"], "Ada");

        let merged = backend
            .merge_record("user", &id, serde_json::json!({"name": "Grace"}))
            .await
            .unwrap();
        assert_eq!(merged["name"], "Grace");

        backend.delete_record("user", &id).await.unwrap();
        assert!(backend.get_record("user", &id).await.unwrap().is_none());
    }

    async fn unique_backend() -> InMemoryBackend {
        let backend = InMemoryBackend::new();
        backend
            .define_unique_index("member", "email")
            .await
            .unwrap();
        backend
            .define_unique_index("member", "email")
            .await
            .unwrap();
        backend
            .create_record("member", serde_json::json!({"id": "m1", "email": "a@x"}))
            .await
            .unwrap();
        backend
    }

    #[tokio::test]
    async fn unique_index_allows_distinct_null_and_own_value_happy() {
        let backend = unique_backend().await;
        backend
            .create_record("member", serde_json::json!({"id": "m2", "email": "b@x"}))
            .await
            .unwrap();
        backend
            .create_record("member", serde_json::json!({"id": "m3", "email": null}))
            .await
            .unwrap();
        backend
            .create_record("member", serde_json::json!({"id": "m4"}))
            .await
            .unwrap();
        backend
            .update_record(
                "member",
                "m1",
                serde_json::json!({"id": "m1", "email": "a@x", "n": 1}),
            )
            .await
            .unwrap();
        backend
            .merge_record("member", "m1", serde_json::json!({"n": 2}))
            .await
            .unwrap();
        backend
            .upsert_record("member", "m1", serde_json::json!({"email": "a@x"}))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn unique_index_rejects_duplicates_on_every_write_sad() {
        let backend = unique_backend().await;
        backend
            .create_record("member", serde_json::json!({"id": "m2", "email": "b@x"}))
            .await
            .unwrap();
        let dup = serde_json::json!({"id": "m2", "email": "a@x"});
        let errors = [
            backend
                .create_record("member", serde_json::json!({"id": "m9", "email": "a@x"}))
                .await,
            backend.update_record("member", "m2", dup.clone()).await,
            backend
                .merge_record("member", "m2", serde_json::json!({"email": "a@x"}))
                .await,
            backend
                .compare_and_merge_record(
                    "member",
                    "m2",
                    "email",
                    &serde_json::json!("b@x"),
                    serde_json::json!({"email": "a@x"}),
                )
                .await,
            backend.upsert_record("member", "m2", dup).await,
        ];
        for err in errors {
            assert_eq!(
                err.unwrap_err().as_unique_violation(),
                Some(("member", "email"))
            );
        }
        let m2 = backend.get_record("member", "m2").await.unwrap().unwrap();
        assert_eq!(m2["email"], "b@x");
        assert!(backend.get_record("member", "m9").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn unique_index_batch_clash_writes_nothing_sad() {
        let backend = unique_backend().await;
        let err = backend
            .apply_batch(vec![
                WriteOp::Create {
                    table: "member".into(),
                    content: serde_json::json!({"id": "m2", "email": "b@x"}),
                },
                WriteOp::Create {
                    table: "member".into(),
                    content: serde_json::json!({"id": "m3", "email": "b@x"}),
                },
            ])
            .await
            .unwrap_err();
        assert_eq!(err.as_unique_violation(), Some(("member", "email")));
        assert!(backend.get_record("member", "m2").await.unwrap().is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn unique_index_racing_creates_keep_one_row() {
        let backend = std::sync::Arc::new(InMemoryBackend::new());
        backend
            .define_unique_index("member", "email")
            .await
            .unwrap();
        let mut writes = tokio::task::JoinSet::new();
        for i in 0..20 {
            let backend = std::sync::Arc::clone(&backend);
            writes.spawn(async move {
                backend
                    .create_record(
                        "member",
                        serde_json::json!({"id": format!("m{i}"), "email": "race@x"}),
                    )
                    .await
            });
        }
        let mut ok = 0;
        while let Some(write) = writes.join_next().await {
            if write.unwrap().is_ok() {
                ok += 1;
            }
        }
        assert_eq!(ok, 1);
    }

    #[tokio::test]
    async fn compare_and_merge_writes_when_field_matches_happy() {
        let backend = InMemoryBackend::new();
        let created = backend
            .create_record("rule", serde_json::json!({"version": 1, "name": "a"}))
            .await
            .unwrap();
        let id = storage_id_from_content(&created).expect("record id");
        let merged = backend
            .compare_and_merge_record(
                "rule",
                &id,
                "version",
                &serde_json::json!(1),
                serde_json::json!({"version": 2, "name": "b"}),
            )
            .await
            .unwrap();
        assert_eq!(merged["version"], 2);
        assert_eq!(merged["name"], "b");
    }

    #[tokio::test]
    async fn compare_and_merge_stale_value_conflicts_sad() {
        let backend = InMemoryBackend::new();
        let created = backend
            .create_record("rule", serde_json::json!({"version": 2, "name": "a"}))
            .await
            .unwrap();
        let id = storage_id_from_content(&created).expect("record id");
        let err = backend
            .compare_and_merge_record(
                "rule",
                &id,
                "version",
                &serde_json::json!(1),
                serde_json::json!({"name": "stale"}),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Conflict(_)), "{err:?}");
        let row = backend.get_record("rule", &id).await.unwrap().unwrap();
        assert_eq!(row["name"], "a");
    }

    #[tokio::test]
    async fn compare_and_merge_missing_field_is_null_and_missing_row_not_found() {
        let backend = InMemoryBackend::new();
        let created = backend
            .create_record("rule", serde_json::json!({"name": "a"}))
            .await
            .unwrap();
        let id = storage_id_from_content(&created).expect("record id");
        backend
            .compare_and_merge_record(
                "rule",
                &id,
                "lock",
                &serde_json::Value::Null,
                serde_json::json!({"lock": "held"}),
            )
            .await
            .unwrap();
        let err = backend
            .compare_and_merge_record(
                "rule",
                "nope",
                "lock",
                &serde_json::Value::Null,
                serde_json::json!({"lock": "held"}),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, Error::NotFound(_)), "{err:?}");
    }

    fn pending_query(model: &str, ids: &[&str]) -> CompiledQuery {
        let mut params = vec![
            ("model".to_string(), serde_json::json!(model)),
            ("status".to_string(), serde_json::json!("pending_deletion")),
        ];
        let mut ors = Vec::new();
        for (i, id) in ids.iter().enumerate() {
            ors.push(format!("record_id = $record_id_{i}"));
            params.push((format!("record_id_{i}"), serde_json::json!(id)));
        }
        CompiledQuery::new(
            format!(
                "SELECT record_id FROM valence_data_ownership WHERE valence_model = $model \
                 AND status = $status AND ({})",
                ors.join(" OR ")
            ),
            params,
        )
    }

    async fn sorted_ids(backend: &InMemoryBackend, q: &CompiledQuery) -> Vec<String> {
        let mut out: Vec<String> = backend
            .execute_compiled_query(q)
            .await
            .unwrap()
            .into_iter()
            .map(|r| r["record_id"].as_str().unwrap().to_string())
            .collect();
        out.sort();
        out
    }

    /// Same writes against an indexed and a plain backend must give the same answers,
    /// including after status merges and deletes.
    #[tokio::test]
    async fn define_index_keeps_query_results_happy() {
        let plain = InMemoryBackend::new();
        let indexed = InMemoryBackend::new();
        // Index defined after some rows exist, to cover the backfill.
        for b in [&plain, &indexed] {
            for (id, model, status) in [
                ("o1", "team", "active"),
                ("o2", "team", "pending_deletion"),
                ("o3", "org", "pending_deletion"),
            ] {
                b.upsert_record(
                    "valence_data_ownership",
                    id,
                    serde_json::json!({"valence_model": model, "record_id": id, "status": status}),
                )
                .await
                .unwrap();
            }
        }
        indexed
            .define_index("valence_data_ownership", &["valence_model", "status"])
            .await
            .unwrap();
        indexed
            .define_index("valence_data_ownership", &["valence_model", "status"])
            .await
            .expect("second define is a no-op");

        let all = ["o1", "o2", "o3", "o4"];
        let q = pending_query("team", &all);
        assert_eq!(sorted_ids(&indexed, &q).await, vec!["o2"]);
        assert_eq!(sorted_ids(&plain, &q).await, sorted_ids(&indexed, &q).await);

        for b in [&plain, &indexed] {
            b.merge_record(
                "valence_data_ownership",
                "o1",
                serde_json::json!({"status": "pending_deletion"}),
            )
            .await
            .unwrap();
            b.merge_record(
                "valence_data_ownership",
                "o2",
                serde_json::json!({"status": "deleted"}),
            )
            .await
            .unwrap();
            b.create_record(
                "valence_data_ownership",
                serde_json::json!({"id": "o4", "valence_model": "team", "record_id": "o4", "status": "pending_deletion"}),
            )
            .await
            .unwrap();
        }
        assert_eq!(sorted_ids(&indexed, &q).await, vec!["o1", "o4"]);
        assert_eq!(sorted_ids(&plain, &q).await, sorted_ids(&indexed, &q).await);

        for b in [&plain, &indexed] {
            b.delete_record("valence_data_ownership", "o1")
                .await
                .unwrap();
        }
        assert_eq!(sorted_ids(&indexed, &q).await, vec!["o4"]);
        assert_eq!(sorted_ids(&plain, &q).await, sorted_ids(&indexed, &q).await);

        // A query that doesn't pin every indexed field still sees every row.
        let by_model = CompiledQuery::new(
            "SELECT * FROM valence_data_ownership WHERE valence_model = $model".into(),
            vec![("model".into(), serde_json::json!("team"))],
        );
        assert_eq!(
            indexed
                .execute_compiled_query(&by_model)
                .await
                .unwrap()
                .len(),
            plain.execute_compiled_query(&by_model).await.unwrap().len()
        );
    }

    fn layout_field(
        name: &str,
        primary_key: bool,
        unique: bool,
        indexed: bool,
    ) -> valence_core::storage_layout::LayoutField {
        valence_core::storage_layout::LayoutField {
            name: name.into(),
            storage: valence_core::storage_layout::FieldStorage::String,
            primary_key,
            nullable: !primary_key,
            unique,
            indexed,
            default: None,
            record_table: None,
        }
    }

    #[tokio::test]
    async fn typed_table_indexes_indexed_and_unique_fields_happy() {
        let backend = InMemoryBackend::new();
        let layout = valence_core::storage_layout::StorageLayout {
            table: "permission".into(),
            fields: vec![
                layout_field("id", true, true, false),
                layout_field("name", false, false, true),
                layout_field("email", false, true, false),
                layout_field("note", false, false, false),
            ],
            retired: Vec::new(),
        };
        backend.sync_typed_table(&layout).await.unwrap();
        // Idempotent: a second boot sync must not stack duplicate indexes.
        backend.sync_typed_table(&layout).await.unwrap();
        {
            let indexes = backend.indexes.read().unwrap();
            let list = indexes.get("permission").expect("indexes for permission");
            assert_eq!(list.len(), 2);
            assert!(list.iter().any(|i| i.covers(&["name"])));
            assert!(list.iter().any(|i| i.covers(&["email"])));
        }
        for (id, name) in [("p1", "team.view"), ("p2", "team.edit")] {
            backend
                .upsert_record("permission", id, serde_json::json!({"name": name}))
                .await
                .unwrap();
        }
        let q = CompiledQuery::new(
            "SELECT * FROM permission WHERE name = $n LIMIT 1".into(),
            vec![("n".into(), serde_json::json!("team.edit"))],
        );
        let rows = backend.execute_compiled_query(&q).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["name"], "team.edit");
    }

    #[tokio::test]
    async fn apply_batch_keeps_equality_index_current_happy() {
        let backend = InMemoryBackend::new();
        backend.define_index("item", &["name"]).await.unwrap();
        backend
            .upsert_record("item", "a", serde_json::json!({"id": "a", "name": "old"}))
            .await
            .unwrap();
        backend
            .apply_batch(vec![
                WriteOp::Update {
                    table: "item".into(),
                    id: "a".into(),
                    content: serde_json::json!({"id": "a", "name": "new"}),
                },
                WriteOp::Create {
                    table: "item".into(),
                    content: serde_json::json!({"id": "b", "name": "old"}),
                },
            ])
            .await
            .unwrap();
        let by_name = |name: &str| {
            CompiledQuery::new(
                "SELECT * FROM item WHERE name = $n".into(),
                vec![("n".into(), serde_json::json!(name))],
            )
        };
        let old = backend
            .execute_compiled_query(&by_name("old"))
            .await
            .unwrap();
        assert_eq!(old.len(), 1);
        assert_eq!(old[0]["id"], "b");
        let new = backend
            .execute_compiled_query(&by_name("new"))
            .await
            .unwrap();
        assert_eq!(new.len(), 1);
        assert_eq!(new[0]["id"], "a");
    }

    #[tokio::test]
    async fn define_index_without_fields_is_rejected_sad() {
        let backend = InMemoryBackend::new();
        assert!(backend.define_index("t", &[]).await.is_err());
    }

    #[test]
    fn ttl_capability_is_deferred() {
        let backend = InMemoryBackend::new();
        assert_eq!(
            backend.ttl_capability(),
            valence_core::ttl::BackendTtlCapability::Deferred
        );
    }
}
