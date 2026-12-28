//! Postgres storage engine.

use sqlx::postgres::PgPool;

use valence_backend_sql::{
    apply_batch_postgres, apply_ttl_policy_postgres, compare_and_merge_record_postgres,
    create_record_postgres, define_index_postgres, define_unique_index_postgres,
    delete_record_postgres, ensure_edges_postgres, ensure_table_postgres,
    ensure_typed_table_postgres, execute_select_postgres, get_edge_sources_postgres,
    get_edge_targets_many_postgres, get_edge_targets_postgres, get_record_postgres,
    inspect_typed_layout_postgres, merge_record_postgres, read_schema_version_postgres,
    relate_edge_postgres, scan_edges_postgres, scan_table_typed_postgres, sql_capabilities,
    sync_typed_table_postgres, ttl_deferred, unrelate_edge_postgres, update_record_postgres,
    write_schema_version_postgres, WriteEnsureCache,
};
use valence_core::backend::{DatabaseBackend, EdgeRow, WriteOp};
use valence_core::compiled_query::CompiledQuery;
use valence_core::error::{Error, Result};
use valence_core::record_id::RecordId;
use valence_core::ttl::SchemaTtlPolicy;
use valence_core::{Database, DatabaseFromEngine, KnownEngines};

/// Stable engine slug for router keys (`postgres:logical_name`).
pub const ENGINE_ID: &str = KnownEngines::POSTGRES;

/// Schema evaluator const for `database:` routing.
pub const PRIMARY: DatabaseFromEngine = Database::from_engine("primary", ENGINE_ID);

/// Postgres-backed [`DatabaseBackend`] using typed columns (JSONB cells for `Json` fields).
///
/// # Examples
///
/// ```ignore
/// use std::sync::Arc;
/// use valence::{
///     valence_schema, Database, DatabaseFromEngine, FieldType, PostgresBackend, Valence,
///     POSTGRES_ENGINE_ID,
/// };
///
/// const COUNTER_DB: DatabaseFromEngine =
///     Database::from_engine("default", POSTGRES_ENGINE_ID);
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
/// // Reads DATABASE_URL.
/// let backend = PostgresBackend::from_env().await?;
/// let valence = Valence::builder()
///     .add_backend("default", Arc::new(backend))
///     .build()?;
/// assert_eq!(
///     valence.backend_for_table("counter")?.engine_id(),
///     POSTGRES_ENGINE_ID
/// );
/// # Ok::<(), valence::Error>(())
/// ```
#[derive(Debug, Clone)]
pub struct PostgresBackend {
    pool: PgPool,
    layout_ensured: WriteEnsureCache,
}

impl PostgresBackend {
    /// Start a builder for explicit host wiring.
    pub fn builder() -> crate::config::PostgresBackendBuilder {
        crate::config::PostgresBackendBuilder::new()
    }

    /// Connect using env defaults via builder (shorthand).
    ///
    /// # Errors
    ///
    /// Returns an error if `DATABASE_URL` is missing or the connection fails.
    pub async fn from_env() -> Result<Self> {
        Self::builder().from_env_defaults().build().await
    }

    /// Connect using a Postgres connection URL.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Database`] if connecting or ensuring the edges schema fails.
    pub async fn connect(url: &str) -> Result<Self> {
        let pool = PgPool::connect(url)
            .await
            .map_err(|e| Error::database(e.to_string()))?;
        ensure_edges_postgres(&pool).await?;
        Ok(Self {
            pool,
            layout_ensured: WriteEnsureCache::new(),
        })
    }

    /// Borrow the underlying pool.
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// Check out one pool connection for a single backend op.
    async fn conn(&self) -> Result<sqlx::pool::PoolConnection<sqlx::Postgres>> {
        self.pool
            .acquire()
            .await
            .map_err(|e| Error::database(e.to_string()))
    }
}

#[async_trait::async_trait]
impl DatabaseBackend for PostgresBackend {
    fn engine_id(&self) -> &'static str {
        ENGINE_ID
    }

    fn capabilities(&self) -> valence_core::BackendCapabilities {
        sql_capabilities("postgres")
    }

    async fn execute_compiled_query(
        &self,
        compiled: &CompiledQuery,
    ) -> Result<Vec<serde_json::Value>> {
        execute_select_postgres(&self.pool, compiled, "").await
    }

    async fn ensure_schemaless_table(&self, table: &str) -> Result<()> {
        ensure_table_postgres(&mut *self.conn().await?, table).await
    }

    async fn inspect_typed_layout(
        &self,
        table: &str,
    ) -> Result<Option<valence_core::storage_layout::StorageLayout>> {
        inspect_typed_layout_postgres(&mut *self.conn().await?, table).await
    }

    async fn ensure_typed_table(
        &self,
        layout: &valence_core::storage_layout::StorageLayout,
    ) -> Result<()> {
        ensure_typed_table_postgres(&mut *self.conn().await?, layout).await
    }

    async fn sync_typed_table(
        &self,
        layout: &valence_core::storage_layout::StorageLayout,
    ) -> Result<()> {
        sync_typed_table_postgres(&self.pool, layout).await
    }

    async fn read_schema_version(&self, table: &str) -> Result<Option<String>> {
        read_schema_version_postgres(&self.pool, table).await
    }

    async fn write_schema_version(&self, table: &str, version: &str) -> Result<()> {
        write_schema_version_postgres(&self.pool, table, version).await
    }

    async fn get_record(&self, table: &str, id: &str) -> Result<Option<serde_json::Value>> {
        get_record_postgres(&mut *self.conn().await?, table, id).await
    }

    async fn create_record(
        &self,
        table: &str,
        content: serde_json::Value,
    ) -> Result<serde_json::Value> {
        create_record_postgres(
            &mut *self.conn().await?,
            table,
            content,
            &self.layout_ensured,
        )
        .await
    }

    async fn update_record(
        &self,
        table: &str,
        id: &str,
        content: serde_json::Value,
    ) -> Result<serde_json::Value> {
        update_record_postgres(
            &mut *self.conn().await?,
            table,
            id,
            content,
            &self.layout_ensured,
        )
        .await
    }

    async fn merge_record(
        &self,
        table: &str,
        id: &str,
        patch: serde_json::Value,
    ) -> Result<serde_json::Value> {
        merge_record_postgres(
            &mut *self.conn().await?,
            table,
            id,
            patch,
            &self.layout_ensured,
        )
        .await
    }

    async fn compare_and_merge_record(
        &self,
        table: &str,
        id: &str,
        field: &str,
        expected: &serde_json::Value,
        patch: serde_json::Value,
    ) -> Result<serde_json::Value> {
        compare_and_merge_record_postgres(
            &mut *self.conn().await?,
            table,
            id,
            field,
            expected,
            patch,
            &self.layout_ensured,
        )
        .await
    }

    async fn upsert_record(
        &self,
        table: &str,
        id: &str,
        content: serde_json::Value,
    ) -> Result<serde_json::Value> {
        if self.get_record(table, id).await?.is_some() {
            self.update_record(table, id, content).await
        } else {
            let mut c = content;
            if let Some(obj) = c.as_object_mut() {
                obj.insert("id".into(), serde_json::json!({"table": table, "id": id}));
            }
            self.create_record(table, c).await
        }
    }

    async fn delete_record(&self, table: &str, id: &str) -> Result<()> {
        delete_record_postgres(&mut *self.conn().await?, table, id).await
    }

    async fn relate_edge(&self, from: &RecordId, edge_table: &str, to: &RecordId) -> Result<()> {
        relate_edge_postgres(&self.pool, from, edge_table, to).await
    }

    async fn unrelate_edge(&self, from: &RecordId, edge_table: &str, to: &RecordId) -> Result<()> {
        unrelate_edge_postgres(&self.pool, from, edge_table, to).await
    }

    async fn get_edge_targets(&self, from: &RecordId, edge_table: &str) -> Result<Vec<RecordId>> {
        get_edge_targets_postgres(&self.pool, from, edge_table).await
    }

    async fn get_edge_targets_many(
        &self,
        from: &[RecordId],
        edge_table: &str,
    ) -> Result<Vec<Vec<RecordId>>> {
        get_edge_targets_many_postgres(&self.pool, from, edge_table).await
    }

    async fn get_edge_sources(&self, to: &RecordId, edge_table: &str) -> Result<Vec<RecordId>> {
        get_edge_sources_postgres(&self.pool, to, edge_table).await
    }

    async fn define_unique_index(&self, table: &str, field: &str) -> Result<()> {
        define_unique_index_postgres(&self.pool, table, field, &self.layout_ensured).await
    }

    async fn scan_table(
        &self,
        table: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<serde_json::Value>> {
        scan_table_typed_postgres(&self.pool, table, after, limit).await
    }

    async fn scan_edges(
        &self,
        edge_type: Option<&str>,
        after: Option<&EdgeRow>,
        limit: usize,
    ) -> Result<Vec<EdgeRow>> {
        scan_edges_postgres(&self.pool, edge_type, after, limit).await
    }

    async fn define_index(&self, table: &str, fields: &[&str]) -> Result<()> {
        define_index_postgres(&self.pool, table, fields, &self.layout_ensured).await
    }

    fn ttl_capability(&self) -> valence_core::ttl::BackendTtlCapability {
        ttl_deferred()
    }

    async fn apply_ttl_policy(&self, table: &str, policy: &SchemaTtlPolicy) -> Result<()> {
        apply_ttl_policy_postgres(&self.pool, table, policy, &self.layout_ensured).await
    }

    async fn apply_batch(&self, ops: Vec<WriteOp>) -> Result<Vec<serde_json::Value>> {
        apply_batch_postgres(&self.pool, ops, &self.layout_ensured).await
    }
}
