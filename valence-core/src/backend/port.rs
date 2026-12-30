//! [`DatabaseBackend`] port and capability metadata.

use crate::compiled_query::CompiledQuery;
use crate::error::{Error, Result};
use crate::record_id::RecordId;
use crate::ttl::{BackendTtlCapability, SchemaTtlPolicy};
use std::any::Any;

/// Capabilities advertised by a storage adapter (telemetry labels and contract tests).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BackendCapabilities {
    /// Whether [`DatabaseBackend::merge_record`] is supported (not the default error stub).
    pub supports_merge: bool,
    /// Whether graph edge methods (`relate_edge`, `unrelate_edge`, `get_edge_targets`) are supported.
    pub supports_graph_edges: bool,
    /// Whether [`DatabaseBackend::apply_batch`] applies a batch atomically (not the default error stub).
    pub supports_transactions: bool,
    /// Short label attached to instrumentation counters (e.g. `"mem"`, `"surrealdb"`).
    pub telemetry_label: &'static str,
}

impl BackendCapabilities {
    /// Capabilities for the in-memory reference adapter.
    #[must_use]
    pub const fn mem() -> Self {
        Self {
            supports_merge: true,
            supports_graph_edges: true,
            supports_transactions: true,
            telemetry_label: "mem",
        }
    }
}

/// One directed edge as stored by a backend (`from --edge_type--> to`).
///
/// Also used as the keyset cursor for [`DatabaseBackend::scan_edges`]: pass the last
/// row of a page as `after` to fetch the next one.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct EdgeRow {
    /// Source record.
    pub from: RecordId,
    /// Edge table / type name.
    pub edge_type: String,
    /// Target record.
    pub to: RecordId,
}

/// One write inside a [`DatabaseBackend::apply_batch`] call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriteOp {
    /// Same as [`DatabaseBackend::create_record`].
    Create {
        /// Target table.
        table: String,
        /// Row content.
        content: serde_json::Value,
    },
    /// Same as [`DatabaseBackend::update_record`].
    Update {
        /// Target table.
        table: String,
        /// Primary key of the row to replace.
        id: String,
        /// Replacement content.
        content: serde_json::Value,
    },
    /// Same as [`DatabaseBackend::merge_record`].
    Merge {
        /// Target table.
        table: String,
        /// Primary key of the row to patch.
        id: String,
        /// Partial JSON object.
        patch: serde_json::Value,
    },
    /// Same as [`DatabaseBackend::upsert_record`].
    Upsert {
        /// Target table.
        table: String,
        /// Explicit primary key.
        id: String,
        /// Row content.
        content: serde_json::Value,
    },
    /// Same as [`DatabaseBackend::delete_record`].
    Delete {
        /// Target table.
        table: String,
        /// Primary key of the row to delete.
        id: String,
    },
    /// Same as [`DatabaseBackend::compare_and_merge_record`]: a guarded patch. When the row
    /// is gone ([`Error::NotFound`]) or `field` no longer equals `expected`
    /// ([`Error::Conflict`]), the whole batch fails and nothing is written.
    CompareAndMerge {
        /// Target table.
        table: String,
        /// Primary key of the row to patch.
        id: String,
        /// Field whose stored value guards the write.
        field: String,
        /// Value `field` must still hold (`null` also matches a missing field).
        expected: serde_json::Value,
        /// Partial JSON object.
        patch: serde_json::Value,
    },
    /// A guard that writes nothing: the whole batch fails with [`Error::PreconditionFailed`]
    /// unless at least `at_least` rows of `table` match every `(field, value)` pair in
    /// `filter` (`null` also matches a missing field). Returns `Value::Null`.
    ///
    /// The guard counts rows as they stand at its place in the batch, so writes queued
    /// before it are included. Put it before the writes it protects to check the state the
    /// batch starts from. It counts stored rows with no read privacy; it only tells the
    /// caller whether the threshold held.
    ///
    /// Only an "at least" bound is offered: rows another writer inserts can only raise the
    /// count, so backends hold it by locking the rows they counted (SQLite takes the write
    /// lock when the batch begins, Postgres locks the matching rows `FOR UPDATE`).
    RequireCount {
        /// Table whose rows are counted.
        table: String,
        /// Field equalities every counted row must satisfy (all of them).
        filter: Vec<(String, serde_json::Value)>,
        /// Fewest matching rows for the batch to go ahead.
        at_least: u64,
    },
}

impl WriteOp {
    /// Table this operation writes to.
    #[must_use]
    pub fn table(&self) -> &str {
        match self {
            Self::Create { table, .. }
            | Self::Update { table, .. }
            | Self::Merge { table, .. }
            | Self::Upsert { table, .. }
            | Self::Delete { table, .. }
            | Self::CompareAndMerge { table, .. }
            | Self::RequireCount { table, .. } => table,
        }
    }
}

/// Storage engine behind Valence: CRUD, compiled queries, and graph edges.
///
/// `valence-core` defines this trait only — no engine SDKs. Third-party adapters
/// implement it in separate crates and register instances on [`crate::ValenceBuilder`].
///
/// | Concern | Contract |
/// |---------|----------|
/// | [`engine_id`](Self::engine_id) | **Open** slug (not a closed enum) |
/// | [`capabilities`](Self::capabilities) | Merge/graph support + telemetry label |
/// | CRUD / queries / edges / TTL | Per-method contracts below |
///
/// Router keys combine a logical name with [`engine_id`](Self::engine_id) via
/// [`crate::router_key()`].
///
/// # Implementing a published adapter
///
/// 1. Depend on `valence-core` only (+ `async-trait`, etc.).
/// 2. `impl DatabaseBackend` and export `pub const ENGINE_ID: &str`.
/// 3. Export a schema evaluator, e.g. `pub const PRIMARY: DatabaseFromEngine =
///    Database::from_engine("primary", ENGINE_ID)`.
/// 4. Optional: `XBackend::builder()` with explicit setters; `from_env_defaults()` fills
///    **unset** fields only.
/// 5. Host wires with `.add_backend("primary", Arc::new(adapter))` — no public crate feature.
///
/// Reference: `examples/acme-valence-backend-stub`.
///
/// # Examples
///
/// ```
/// use std::sync::Arc;
/// use valence_backend_mem::{InMemoryBackend, ENGINE_ID};
/// use valence_core::{DatabaseBackend, Valence};
///
/// let backend = Arc::new(InMemoryBackend::new());
/// assert_eq!(backend.engine_id(), ENGINE_ID);
/// let valence = Valence::builder()
///     .add_backend("default", backend)
///     .build()
///     .expect("build");
/// assert_eq!(
///     valence.active_backend().unwrap().engine_id(),
///     ENGINE_ID
/// );
/// ```
#[async_trait::async_trait]
pub trait DatabaseBackend: Send + Sync + std::fmt::Debug + 'static {
    /// Stable **open** engine slug for router keys (see [`crate::router_key()`]).
    ///
    /// First-party constants live in [`crate::KnownEngines`] for ergonomics — that is not
    /// a closed set; third-party crates define their own slugs.
    fn engine_id(&self) -> &'static str;

    /// Adapter capabilities for contract tests and telemetry.
    fn capabilities(&self) -> BackendCapabilities;

    #[doc(hidden)]
    fn as_any_local(&self) -> Option<&dyn Any> {
        None
    }

    /// Select namespace/database on engines that support multi-tenant routing.
    ///
    /// **Contract:** default implementation is a no-op; remote adapters may override.
    async fn use_namespace(&self, ns: &str, db_name: &str) -> Result<()> {
        let _ = (ns, db_name);
        Ok(())
    }

    /// Execute a compiled admin/query statement and return JSON rows.
    ///
    /// **Contract:** must honor parameter binding in `compiled`; empty result sets return `Ok(vec![])`.
    async fn execute_compiled_query(
        &self,
        compiled: &CompiledQuery,
    ) -> Result<Vec<serde_json::Value>>;

    /// Ensure a schemaless table exists before first write.
    ///
    /// **Contract:** default implementation is a no-op; adapters may create tables lazily elsewhere.
    /// Prefer [`Self::ensure_typed_table`] for schema-backed models.
    async fn ensure_schemaless_table(&self, table: &str) -> Result<()> {
        let _ = table;
        Ok(())
    }

    /// Inspect physical columns/fields currently present for `table`.
    ///
    /// **Contract:** default returns `Ok(None)` (unknown / unsupported). Empty table →
    /// `Ok(Some(layout))` with only discovered fields (may be empty aside from conventions).
    async fn inspect_typed_layout(
        &self,
        table: &str,
    ) -> Result<Option<crate::storage_layout::StorageLayout>> {
        let _ = table;
        Ok(None)
    }

    /// Create a typed table/collection from [`crate::storage_layout::StorageLayout`] when missing.
    ///
    /// **Contract:** default falls back to [`Self::ensure_schemaless_table`] using `layout.table`
    /// (deprecated path). SQL / Surreal / Redis adapters override.
    async fn ensure_typed_table(
        &self,
        layout: &crate::storage_layout::StorageLayout,
    ) -> Result<()> {
        self.ensure_schemaless_table(&layout.table).await
    }

    /// Additive sync: add missing fields/indexes from `layout`; refuse drops/renames/type changes.
    ///
    /// **Contract:** default calls [`Self::ensure_typed_table`] (create-only).
    async fn sync_typed_table(&self, layout: &crate::storage_layout::StorageLayout) -> Result<()> {
        self.ensure_typed_table(layout).await
    }

    /// Read last-applied DSL schema version stamp for `table`.
    ///
    /// **Contract:** default returns `Ok(None)` (unsupported / no stamp store).
    async fn read_schema_version(&self, table: &str) -> Result<Option<String>> {
        let _ = table;
        Ok(None)
    }

    /// Persist last-applied DSL schema version stamp for `table`.
    ///
    /// **Contract:** default is a no-op success (unsupported engines).
    async fn write_schema_version(&self, table: &str, version: &str) -> Result<()> {
        let _ = (table, version);
        Ok(())
    }

    /// Fetch one record by primary key.
    ///
    /// **Contract:** returns `Ok(None)` when the row does not exist.
    async fn get_record(&self, table: &str, id: &str) -> Result<Option<serde_json::Value>>;

    /// Insert a new record; content must include any required fields.
    ///
    /// **Contract:** returns the persisted row (including server-assigned fields when applicable).
    async fn create_record(
        &self,
        table: &str,
        content: serde_json::Value,
    ) -> Result<serde_json::Value>;

    /// Replace an existing record by id.
    ///
    /// **Contract:** returns the updated row; errors when the id is missing unless the adapter
    /// supports upsert semantics via [`Self::upsert_record`].
    async fn update_record(
        &self,
        table: &str,
        id: &str,
        content: serde_json::Value,
    ) -> Result<serde_json::Value>;

    /// Patch an existing record with a partial JSON object.
    ///
    /// **Contract:** default returns `Error::Internal` — override when [`BackendCapabilities::supports_merge`]
    /// is `true`.
    async fn merge_record(
        &self,
        table: &str,
        id: &str,
        patch: serde_json::Value,
    ) -> Result<serde_json::Value> {
        let _ = (table, id, patch);
        Err(Error::Internal(
            "merge_record is not supported by this database backend".into(),
        ))
    }

    /// Patch a record only when its stored `field` still equals `expected` (compare-and-set).
    ///
    /// A field missing from the stored row compares as `null`. The check and the write are one
    /// atomic step on the engine, so two writers that read the same value can't both win.
    ///
    /// **Contract:** returns the patched row. Returns [`Error::NotFound`] when the row is absent
    /// and [`Error::Conflict`] when `field` holds another value, writing nothing in either case.
    /// Default returns `Error::Internal`; every bundled backend overrides it.
    async fn compare_and_merge_record(
        &self,
        table: &str,
        id: &str,
        field: &str,
        expected: &serde_json::Value,
        patch: serde_json::Value,
    ) -> Result<serde_json::Value> {
        let _ = (table, id, field, expected, patch);
        Err(Error::Internal(format!(
            "compare_and_merge_record not supported for {}",
            self.engine_id()
        )))
    }

    /// Create or replace a record by explicit id.
    async fn upsert_record(
        &self,
        table: &str,
        id: &str,
        content: serde_json::Value,
    ) -> Result<serde_json::Value>;

    /// Delete one record by primary key.
    ///
    /// **Contract:** succeeds when the row is already absent (idempotent delete).
    async fn delete_record(&self, table: &str, id: &str) -> Result<()>;

    /// Create a directed graph edge from `from` to `to` through `edge_table`.
    async fn relate_edge(&self, from: &RecordId, edge_table: &str, to: &RecordId) -> Result<()>;

    /// Remove a directed graph edge.
    ///
    /// **Contract:** idempotent when the edge does not exist.
    async fn unrelate_edge(&self, from: &RecordId, edge_table: &str, to: &RecordId) -> Result<()>;

    /// List target record ids reachable via outgoing edges in `edge_table`.
    async fn get_edge_targets(&self, from: &RecordId, edge_table: &str) -> Result<Vec<RecordId>>;

    /// List the outgoing `edge_table` targets of every record in `from` in one call.
    ///
    /// Returns one list per entry of `from`, in the same order; a source with no edges gets
    /// an empty list, and a source listed twice gets its targets twice.
    ///
    /// **Contract:** default calls [`Self::get_edge_targets`] once per source. Adapters
    /// that can read many sources in one round trip (SQLite, Postgres, in-memory) override
    /// it; wrappers should forward to their inner backend.
    async fn get_edge_targets_many(
        &self,
        from: &[RecordId],
        edge_table: &str,
    ) -> Result<Vec<Vec<RecordId>>> {
        let mut out = Vec::with_capacity(from.len());
        for source in from {
            out.push(self.get_edge_targets(source, edge_table).await?);
        }
        Ok(out)
    }

    /// List source record ids with an outgoing edge to `to` in `edge_table`.
    ///
    /// **Contract:** default returns an empty list (adapters that store edges should override).
    async fn get_edge_sources(&self, to: &RecordId, edge_table: &str) -> Result<Vec<RecordId>> {
        let _ = (to, edge_table);
        Ok(Vec::new())
    }

    /// Enumerate one page of rows in `table`, ordered by primary key.
    ///
    /// Rows are returned in the same wire shape as [`Self::get_record`]. `after` is the
    /// last primary key of the previous page (exclusive); `None` starts at the beginning.
    /// A missing table returns `Ok(vec![])`. A page shorter than `limit` is the last one.
    ///
    /// This reads below privacy policy, like the rest of the port: the caller owns the
    /// actor and privacy decision.
    ///
    /// **Contract:** default returns `Error::Internal` — override for engines that can
    /// enumerate a table (SQLite and Postgres do).
    async fn scan_table(
        &self,
        table: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<serde_json::Value>> {
        let _ = (table, after, limit);
        Err(Error::Internal(format!(
            "scan_table not supported for {}",
            self.engine_id()
        )))
    }

    /// Enumerate one page of edges, ordered by `(from table, from id, edge type, to table, to id)`.
    ///
    /// `edge_type` restricts the scan to one edge table; `after` is the last row of the
    /// previous page (exclusive). A page shorter than `limit` is the last one.
    ///
    /// **Contract:** default returns `Error::Internal` — override for engines that store
    /// edges in an enumerable form.
    async fn scan_edges(
        &self,
        edge_type: Option<&str>,
        after: Option<&EdgeRow>,
        limit: usize,
    ) -> Result<Vec<EdgeRow>> {
        let _ = (edge_type, after, limit);
        Err(Error::Internal(format!(
            "scan_edges not supported for {}",
            self.engine_id()
        )))
    }

    /// Define a unique index on `table.field` when the engine supports DDL.
    ///
    /// **Contract:** default returns `Error::Internal`.
    async fn define_unique_index(&self, table: &str, field: &str) -> Result<()> {
        let _ = (table, field);
        Err(Error::Internal(format!(
            "define_unique_index not supported for {}",
            self.engine_id()
        )))
    }

    /// Define a non-unique lookup index on `fields` of `table` (idempotent).
    ///
    /// Queries return the same rows with or without it; the index only makes equality
    /// filters on these fields cheaper.
    ///
    /// **Contract:** default is a no-op, for engines without secondary indexes.
    async fn define_index(&self, table: &str, fields: &[&str]) -> Result<()> {
        let _ = (table, fields);
        Ok(())
    }

    /// Whether this adapter can apply schema TTL policies natively.
    fn ttl_capability(&self) -> BackendTtlCapability {
        BackendTtlCapability::Unsupported
    }

    /// Apply a schema TTL policy to `table` when supported.
    ///
    /// **Contract:** default is a no-op.
    async fn apply_ttl_policy(&self, _table: &str, _policy: &SchemaTtlPolicy) -> Result<()> {
        Ok(())
    }

    /// Apply several writes as one all-or-nothing unit on this backend.
    ///
    /// **Contract:** returns one row per op in order (`Value::Null` for deletes). When any op
    /// fails, none of the batch is visible afterwards. Default returns `Error::Internal` —
    /// override when [`BackendCapabilities::supports_transactions`] is `true`.
    async fn apply_batch(&self, ops: Vec<WriteOp>) -> Result<Vec<serde_json::Value>> {
        let _ = ops;
        Err(Error::Internal(
            "apply_batch is not supported by this database backend".into(),
        ))
    }
}
