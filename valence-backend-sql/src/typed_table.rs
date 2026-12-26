//! Typed SQL table DDL and row encode/decode (schema-driven columns).

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use tokio::sync::Mutex as AsyncMutex;

use serde_json::{Map, Value};
use sqlx::{Column, Row};
use valence_core::error::{Error, Result};
use valence_core::safe_ident::quote_sql_ident;
use valence_core::schema::SchemaRegistry;
use valence_core::storage_layout::{
    coerce_for_storage, decode_sql_cell, layout_diff, postgres_add_column, postgres_drop_default,
    postgres_set_default, postgres_set_not_null, postgres_set_nullable, row_from_columns,
    split_record_fields, sql_bind_text, sqlite_add_column, validate_write_types, AdditiveOp,
    FieldStorage, LayoutField, SafeTweak, StorageLayout,
};
use valence_core::KnownEngines;
use valence_core::{IndexMethod, SchemaIndex};

use crate::sqlite_ops::assert_safe_table;

/// Edge junction table (unchanged).
pub use crate::document::{ensure_edges_table_ddl, EDGES_TABLE, ID_COLUMN};

/// Per-backend cache of tables/fields already ensured for writes.
///
/// Skips inspect when every field in the requested layout was already ensured for that table.
#[derive(Debug, Default, Clone)]
pub struct WriteEnsureCache {
    /// table → field names covered by a prior ensure.
    inner: Arc<Mutex<HashMap<String, HashSet<String>>>>,
}

impl WriteEnsureCache {
    /// Empty cache for a new backend connection.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Independent copy of the current entries, for work that may roll back.
    ///
    /// A transaction ensures layouts against the copy; [`Self::merge_from`] folds it back
    /// in only after commit, so rolled-back DDL never marks columns as present.
    #[must_use]
    pub fn snapshot(&self) -> Self {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Self {
            inner: Arc::new(Mutex::new(guard.clone())),
        }
    }

    /// Add every entry of `other` (typically a committed [`Self::snapshot`]) to this cache.
    pub fn merge_from(&self, other: &Self) {
        let theirs = other
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        for (table, fields) in theirs {
            guard.entry(table).or_default().extend(fields);
        }
    }

    fn covers(&self, table: &str, layout: &StorageLayout) -> bool {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(known) = guard.get(table) else {
            return false;
        };
        layout.fields.iter().all(|f| known.contains(&f.name))
    }

    fn record(&self, layout: &StorageLayout) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let entry = guard.entry(layout.table.clone()).or_default();
        for f in &layout.fields {
            entry.insert(f.name.clone());
        }
    }
}

/// Check out one pool connection, so every statement of a multi-step op runs on it.
///
/// An in-memory SQLite pool has a single connection; a helper that went back to the pool
/// while its caller held that connection (or a transaction on it) would wait forever.
pub(crate) async fn acquire<DB: sqlx::Database>(
    pool: &sqlx::Pool<DB>,
) -> Result<sqlx::pool::PoolConnection<DB>> {
    pool.acquire()
        .await
        .map_err(|e| Error::database(e.to_string()))
}

fn registry_table(table: &str) -> bool {
    SchemaRegistry::global().get_full_schema(table).is_some()
}

/// Serialize SQLite `CREATE` / `ALTER` so concurrent mixed-OLTP writers cannot
/// inspect a stale layout and then decode a row by positional index.
static SQLITE_SCHEMA_LOCK: AsyncMutex<()> = AsyncMutex::const_new(());

/// Serialize Postgres `CREATE` / `ALTER` for the same concurrent-write hazard.
static POSTGRES_SCHEMA_LOCK: AsyncMutex<()> = AsyncMutex::const_new(());

/// Create-table DDL for SQLite.
pub fn ensure_typed_ddl_sqlite(layout: &StorageLayout) -> Result<String> {
    layout.to_ddl(KnownEngines::SQLITE)
}

/// Create-table DDL for Postgres.
pub fn ensure_typed_ddl_postgres(layout: &StorageLayout) -> Result<String> {
    layout.to_ddl(KnownEngines::POSTGRES)
}

/// Ensure typed table exists (SQLite).
pub async fn ensure_typed_table_sqlite(
    conn: &mut sqlx::SqliteConnection,
    layout: &StorageLayout,
) -> Result<()> {
    assert_safe_table(&layout.table)?;
    let ddl = ensure_typed_ddl_sqlite(layout)?;
    sqlx::query(sqlx::AssertSqlSafe(ddl))
        .execute(&mut *conn)
        .await
        .map_err(|e| Error::database(e.to_string()))?;
    for f in &layout.fields {
        if f.unique && f.name != "id" {
            define_unique_index_column_sqlite(&mut *conn, &layout.table, &f.name).await?;
        } else if f.indexed && f.name != "id" {
            define_index_column_sqlite(&mut *conn, &layout.table, &f.name).await?;
        }
    }
    define_declared_indexes_sqlite(&mut *conn, &layout.table).await
}

/// Ensure typed table exists (Postgres).
pub async fn ensure_typed_table_postgres(
    conn: &mut sqlx::PgConnection,
    layout: &StorageLayout,
) -> Result<()> {
    assert_safe_table(&layout.table)?;
    let ddl = ensure_typed_ddl_postgres(layout)?;
    sqlx::query(sqlx::AssertSqlSafe(ddl))
        .execute(&mut *conn)
        .await
        .map_err(|e| Error::database(e.to_string()))?;
    for f in &layout.fields {
        if f.unique && f.name != "id" {
            define_unique_index_column_postgres(&mut *conn, &layout.table, &f.name).await?;
        } else if f.indexed && f.name != "id" {
            define_index_column_postgres(&mut *conn, &layout.table, &f.name).await?;
        }
    }
    define_declared_indexes_postgres(&mut *conn, &layout.table).await
}

/// Inspect live SQLite columns → [`valence_core::storage_layout::StorageLayout`] (storage kinds inferred coarsely).
pub async fn inspect_typed_layout_sqlite(
    conn: &mut sqlx::SqliteConnection,
    table: &str,
) -> Result<Option<StorageLayout>> {
    assert_safe_table(table)?;
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "PRAGMA table_info({})",
        quote_sql_ident(table)
    )))
    .fetch_all(&mut *conn)
    .await
    .map_err(|e| Error::database(e.to_string()))?;
    if rows.is_empty() {
        return Ok(None);
    }
    let mut fields = Vec::new();
    for r in rows {
        let name: String = r
            .try_get("name")
            .map_err(|e| Error::database(e.to_string()))?;
        let ctype: String = r
            .try_get::<String, _>("type")
            .unwrap_or_default()
            .to_ascii_uppercase();
        let notnull: i64 = r.try_get("notnull").unwrap_or(0);
        let pk: i64 = r.try_get("pk").unwrap_or(0);
        let default: Option<String> = r.try_get("dflt_value").unwrap_or(None);
        let storage = match ctype.as_str() {
            "INTEGER" => FieldStorage::Integer,
            "REAL" => FieldStorage::Decimal,
            "BOOLEAN" => FieldStorage::Boolean,
            _ => FieldStorage::String,
        };
        fields.push(LayoutField {
            name,
            storage,
            primary_key: pk != 0,
            nullable: notnull == 0 && pk == 0,
            unique: false,
            indexed: false,
            default,
            record_table: None,
        });
    }
    Ok(Some(StorageLayout {
        table: table.to_string(),
        fields,
        retired: Vec::new(),
    }))
}

/// Inspect live Postgres columns.
pub async fn inspect_typed_layout_postgres(
    conn: &mut sqlx::PgConnection,
    table: &str,
) -> Result<Option<StorageLayout>> {
    assert_safe_table(table)?;
    let rows = sqlx::query(
        "SELECT column_name, data_type, is_nullable \
         FROM information_schema.columns \
         WHERE table_schema = 'public' AND table_name = $1 \
         ORDER BY ordinal_position",
    )
    .bind(table)
    .fetch_all(&mut *conn)
    .await
    .map_err(|e| Error::database(e.to_string()))?;
    if rows.is_empty() {
        return Ok(None);
    }
    let mut fields = Vec::new();
    for r in rows {
        let name: String = r
            .try_get("column_name")
            .map_err(|e| Error::database(e.to_string()))?;
        let dtype: String = r.try_get("data_type").unwrap_or_default();
        let nullable: String = r.try_get("is_nullable").unwrap_or_else(|_| "YES".into());
        let storage = match dtype.as_str() {
            "bigint" | "integer" | "smallint" => FieldStorage::Integer,
            "boolean" => FieldStorage::Boolean,
            "double precision" | "real" | "numeric" => FieldStorage::Decimal,
            "jsonb" | "json" => FieldStorage::Json,
            _ => FieldStorage::String,
        };
        fields.push(LayoutField {
            primary_key: name == "id",
            name,
            storage,
            nullable: nullable == "YES",
            unique: false,
            indexed: false,
            default: None,
            record_table: None,
        });
    }
    Ok(Some(StorageLayout {
        table: table.to_string(),
        fields,
        retired: Vec::new(),
    }))
}

/// Additive sync for SQLite.
pub async fn sync_typed_table_sqlite(
    pool: &sqlx::SqlitePool,
    layout: &StorageLayout,
) -> Result<()> {
    let mut conn = acquire(pool).await?;
    let conn = &mut *conn;
    let Some(live) = inspect_typed_layout_sqlite(&mut *conn, &layout.table).await? else {
        return ensure_typed_table_sqlite(&mut *conn, layout).await;
    };
    // Inspect does not know unique/index flags — treat live unique/indexed as false so
    // desired unique/index still emit CREATE INDEX IF NOT EXISTS.
    let diff = layout_diff(layout, &live, KnownEngines::SQLITE)?;
    for op in diff.ops {
        match op {
            AdditiveOp::AddField(f) => {
                let ddl = sqlite_add_column(&layout.table, &f)?;
                sqlx::query(sqlx::AssertSqlSafe(ddl))
                    .execute(&mut *conn)
                    .await
                    .map_err(|e| Error::database(e.to_string()))?;
                if f.unique {
                    define_unique_index_column_sqlite(&mut *conn, &layout.table, &f.name).await?;
                } else if f.indexed {
                    define_index_column_sqlite(&mut *conn, &layout.table, &f.name).await?;
                }
            }
            AdditiveOp::AddUniqueIndex { field } => {
                define_unique_index_column_sqlite(&mut *conn, &layout.table, &field).await?;
            }
            AdditiveOp::AddIndex { field } => {
                define_index_column_sqlite(&mut *conn, &layout.table, &field).await?;
            }
        }
    }
    define_declared_indexes_sqlite(&mut *conn, &layout.table).await?;
    let unsupported = diff
        .tweaks
        .iter()
        .filter(|t| !matches!(t, SafeTweak::SetNullable { .. }))
        .count();
    if unsupported > 0 {
        return Err(Error::Validation(format!(
            "sqlite sync produced {unsupported} safe tweaks (unsupported)"
        )));
    }
    if !diff.tweaks.is_empty() {
        rebuild_typed_table_sqlite(&mut *conn, layout).await?;
    }
    Ok(())
}

/// Suffix of the scratch table [`rebuild_typed_table_sqlite`] copies rows into.
const SQLITE_REBUILD_SUFFIX: &str = "__valence_rebuild";

/// The columns of the rebuilt table, in live order.
///
/// A column the layout declares takes the layout's definition (so a field that turned
/// nullable loses `NOT NULL`). A live column the layout no longer declares (a retired
/// field) is kept, nullable, so no stored value is lost and new rows can still be inserted.
fn sqlite_rebuild_fields(layout: &StorageLayout, live: &StorageLayout) -> Vec<LayoutField> {
    live.fields
        .iter()
        .map(|l| match layout.fields.iter().find(|d| d.name == l.name) {
            Some(d) => d.clone(),
            None => LayoutField {
                nullable: !l.primary_key,
                unique: false,
                indexed: false,
                default: None,
                ..l.clone()
            },
        })
        .collect()
}

/// Relax `NOT NULL` on a live SQLite table by rebuilding it, since SQLite has no
/// `ALTER COLUMN ... DROP NOT NULL`.
///
/// In one transaction: create `<table>__valence_rebuild` with the rebuilt columns (see
/// [`sqlite_rebuild_fields`]), copy every row, drop the old table, rename the new one into
/// place, then recreate the layout's unique, per-field and declared indexes. Column order
/// is kept. Any failure rolls back and leaves the old table as it was.
async fn rebuild_typed_table_sqlite(
    conn: &mut sqlx::SqliteConnection,
    layout: &StorageLayout,
) -> Result<()> {
    use sqlx::Connection as _;

    assert_safe_table(&layout.table)?;
    let _schema = SQLITE_SCHEMA_LOCK.lock().await;
    let Some(live) = inspect_typed_layout_sqlite(&mut *conn, &layout.table).await? else {
        return Ok(());
    };
    let fields = sqlite_rebuild_fields(layout, &live);
    let scratch = format!("{}{SQLITE_REBUILD_SUFFIX}", layout.table);
    assert_safe_table(&scratch)?;
    let scratch_layout = StorageLayout {
        table: scratch.clone(),
        fields: fields.clone(),
        retired: Vec::new(),
    };
    let cols = fields
        .iter()
        .map(|f| quote_sql_ident(&f.name))
        .collect::<Vec<_>>()
        .join(", ");
    let table_q = quote_sql_ident(&layout.table);
    let scratch_q = quote_sql_ident(&scratch);

    let db = |e: sqlx::Error| Error::database(e.to_string());
    let mut tx = conn.begin().await.map_err(db)?;
    let statements = [
        format!("DROP TABLE IF EXISTS {scratch_q}"),
        ensure_typed_ddl_sqlite(&scratch_layout)?,
        format!("INSERT INTO {scratch_q} ({cols}) SELECT {cols} FROM {table_q}"),
        format!("DROP TABLE {table_q}"),
        format!("ALTER TABLE {scratch_q} RENAME TO {table_q}"),
    ];
    for sql in statements {
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .execute(&mut *tx)
            .await
            .map_err(db)?;
    }
    for f in &layout.fields {
        if f.unique && f.name != "id" {
            define_unique_index_column_sqlite(&mut tx, &layout.table, &f.name).await?;
        } else if f.indexed && f.name != "id" {
            define_index_column_sqlite(&mut tx, &layout.table, &f.name).await?;
        }
    }
    define_declared_indexes_sqlite(&mut tx, &layout.table).await?;
    tx.commit().await.map_err(db)?;
    tracing::info!(
        table = %layout.table,
        "rebuilt sqlite typed table to relax NOT NULL"
    );
    Ok(())
}

/// Additive sync for Postgres (includes safe nullability/default tweaks).
pub async fn sync_typed_table_postgres(pool: &sqlx::PgPool, layout: &StorageLayout) -> Result<()> {
    let mut conn = acquire(pool).await?;
    let conn = &mut *conn;
    let Some(live) = inspect_typed_layout_postgres(&mut *conn, &layout.table).await? else {
        return ensure_typed_table_postgres(&mut *conn, layout).await;
    };
    let diff = layout_diff(layout, &live, KnownEngines::POSTGRES)?;
    for op in diff.ops {
        match op {
            AdditiveOp::AddField(f) => {
                let ddl = postgres_add_column(&layout.table, &f)?;
                sqlx::query(sqlx::AssertSqlSafe(ddl))
                    .execute(&mut *conn)
                    .await
                    .map_err(|e| Error::database(e.to_string()))?;
                if f.unique {
                    define_unique_index_column_postgres(&mut *conn, &layout.table, &f.name).await?;
                } else if f.indexed {
                    define_index_column_postgres(&mut *conn, &layout.table, &f.name).await?;
                }
            }
            AdditiveOp::AddUniqueIndex { field } => {
                define_unique_index_column_postgres(&mut *conn, &layout.table, &field).await?;
            }
            AdditiveOp::AddIndex { field } => {
                define_index_column_postgres(&mut *conn, &layout.table, &field).await?;
            }
        }
    }
    define_declared_indexes_postgres(&mut *conn, &layout.table).await?;
    for tweak in diff.tweaks {
        let ddl = match &tweak {
            SafeTweak::SetNullable { field } => postgres_set_nullable(&layout.table, field)?,
            SafeTweak::SetNotNull { field } => postgres_set_not_null(&layout.table, field)?,
            SafeTweak::SetDefault { field, value } => {
                postgres_set_default(&layout.table, field, value)?
            }
            SafeTweak::DropDefault { field } => postgres_drop_default(&layout.table, field)?,
        };
        tracing::info!(
            target: "valence_storage",
            table = layout.table.as_str(),
            ?tweak,
            "valence.storage.safe_tweak"
        );
        sqlx::query(sqlx::AssertSqlSafe(ddl))
            .execute(&mut *conn)
            .await
            .map_err(|e| Error::database(e.to_string()))?;
    }
    Ok(())
}

pub async fn define_unique_index_column_sqlite(
    conn: &mut sqlx::SqliteConnection,
    table: &str,
    field: &str,
) -> Result<()> {
    assert_safe_table(table)?;
    valence_core::safe_ident::assert_safe_ident(field)?;
    let idx = format!("valence_unique_{table}_{field}");
    let q = format!(
        "CREATE UNIQUE INDEX IF NOT EXISTS {idx} ON {} ({})",
        quote_sql_ident(table),
        quote_sql_ident(field)
    );
    sqlx::query(sqlx::AssertSqlSafe(q))
        .execute(&mut *conn)
        .await
        .map_err(|e| Error::database(e.to_string()))?;
    Ok(())
}

pub async fn define_index_column_sqlite(
    conn: &mut sqlx::SqliteConnection,
    table: &str,
    field: &str,
) -> Result<()> {
    assert_safe_table(table)?;
    valence_core::safe_ident::assert_safe_ident(field)?;
    let idx = format!("valence_idx_{table}_{field}");
    let q = format!(
        "CREATE INDEX IF NOT EXISTS {idx} ON {} ({})",
        quote_sql_ident(table),
        quote_sql_ident(field)
    );
    sqlx::query(sqlx::AssertSqlSafe(q))
        .execute(&mut *conn)
        .await
        .map_err(|e| Error::database(e.to_string()))?;
    Ok(())
}

pub async fn define_unique_index_column_postgres(
    conn: &mut sqlx::PgConnection,
    table: &str,
    field: &str,
) -> Result<()> {
    assert_safe_table(table)?;
    valence_core::safe_ident::assert_safe_ident(field)?;
    let idx = format!("valence_unique_{table}_{field}");
    let q = format!(
        "CREATE UNIQUE INDEX IF NOT EXISTS {idx} ON {} ({})",
        quote_sql_ident(table),
        quote_sql_ident(field)
    );
    sqlx::query(sqlx::AssertSqlSafe(q))
        .execute(&mut *conn)
        .await
        .map_err(|e| Error::database(e.to_string()))?;
    Ok(())
}

pub async fn define_index_column_postgres(
    conn: &mut sqlx::PgConnection,
    table: &str,
    field: &str,
) -> Result<()> {
    assert_safe_table(table)?;
    valence_core::safe_ident::assert_safe_ident(field)?;
    let idx = format!("valence_idx_{table}_{field}");
    let q = format!(
        "CREATE INDEX IF NOT EXISTS {idx} ON {} ({})",
        quote_sql_ident(table),
        quote_sql_ident(field)
    );
    sqlx::query(sqlx::AssertSqlSafe(q))
        .execute(&mut *conn)
        .await
        .map_err(|e| Error::database(e.to_string()))?;
    Ok(())
}

/// Indexes the registered schema for `table` declares in its `indexes:` block.
fn declared_indexes(table: &str) -> Vec<SchemaIndex> {
    SchemaRegistry::global()
        .get_schema(table)
        .map(|m| m.schema.indexes.clone())
        .unwrap_or_default()
}

/// `CREATE INDEX IF NOT EXISTS` for one declared index, or `None` when the engine skips it.
///
/// The index is named `valence_ix_<table>_<name>`, so it never shares a name with the
/// per-field `valence_idx_` indexes. `IF NOT EXISTS` keys on that name: rename a declared
/// index to change its columns. Trigram indexes need Postgres with `pg_trgm` installed
/// (`trigram_ok`); SQLite and Postgres without the extension skip them.
///
/// # Errors
///
/// [`Error::Validation`] for an unsafe table or field name, or an index with no parts.
pub fn declared_index_ddl(
    table: &str,
    index: &SchemaIndex,
    trigram_ok: bool,
) -> Result<Option<String>> {
    assert_safe_table(table)?;
    valence_core::safe_ident::assert_safe_ident(&index.name)?;
    if index.parts.is_empty() {
        return Err(Error::Validation(format!(
            "index {} on {table} has no columns",
            index.name
        )));
    }
    if index.method == IndexMethod::Trigram && !trigram_ok {
        return Ok(None);
    }
    let mut parts = Vec::with_capacity(index.parts.len());
    for part in &index.parts {
        valence_core::safe_ident::assert_safe_ident(&part.field)?;
        let col = quote_sql_ident(&part.field);
        let expr = match part.function {
            Some(f) => format!("{}({col})", f.sql_name()),
            None => col,
        };
        parts.push(match (index.method, part.desc) {
            (IndexMethod::Trigram, _) => format!("{expr} gin_trgm_ops"),
            (IndexMethod::BTree, true) => format!("{expr} DESC"),
            (IndexMethod::BTree, false) => expr,
        });
    }
    let using = match index.method {
        IndexMethod::Trigram => " USING gin",
        IndexMethod::BTree => "",
    };
    Ok(Some(format!(
        "CREATE INDEX IF NOT EXISTS {} ON {}{using} ({})",
        quote_sql_ident(&format!("valence_ix_{table}_{}", index.name)),
        quote_sql_ident(table),
        parts.join(", ")
    )))
}

/// Create the registered schema's declared indexes on a SQLite typed table.
///
/// Trigram indexes are skipped: SQLite has no `pg_trgm`.
pub async fn define_declared_indexes_sqlite(
    conn: &mut sqlx::SqliteConnection,
    table: &str,
) -> Result<()> {
    for index in declared_indexes(table) {
        let Some(ddl) = declared_index_ddl(table, &index, false)? else {
            continue;
        };
        sqlx::query(sqlx::AssertSqlSafe(ddl))
            .execute(&mut *conn)
            .await
            .map_err(|e| Error::database(e.to_string()))?;
    }
    Ok(())
}

/// Create the registered schema's declared indexes on a Postgres typed table.
///
/// Trigram indexes are created only when `pg_trgm` is installed; otherwise each is skipped
/// with a warning. Valence never runs `CREATE EXTENSION`.
pub async fn define_declared_indexes_postgres(
    conn: &mut sqlx::PgConnection,
    table: &str,
) -> Result<()> {
    let indexes = declared_indexes(table);
    let trigram_ok = if indexes.iter().any(|i| i.method == IndexMethod::Trigram) {
        sqlx::query("SELECT 1 FROM pg_extension WHERE extname = 'pg_trgm'")
            .fetch_optional(&mut *conn)
            .await
            .map_err(|e| Error::database(e.to_string()))?
            .is_some()
    } else {
        false
    };
    for index in indexes {
        let Some(ddl) = declared_index_ddl(table, &index, trigram_ok)? else {
            tracing::warn!(
                table,
                index = %index.name,
                "skipping trigram index: the pg_trgm extension is not installed"
            );
            continue;
        };
        sqlx::query(sqlx::AssertSqlSafe(ddl))
            .execute(&mut *conn)
            .await
            .map_err(|e| Error::database(e.to_string()))?;
    }
    Ok(())
}

/// Ensure layout columns exist for a write (create table or add missing columns only).
///
/// Schema-backed (registry) tables: at most one inspect/create per process (boot sync owns
/// additive alters). Ad-hoc tables: same once-per-process cache, may add missing columns.
///
/// Unlike [`sync_typed_table_sqlite`], this does **not** refuse extra live columns —
/// ad-hoc writes often send a field subset.
pub async fn ensure_layout_for_write_sqlite(
    conn: &mut sqlx::SqliteConnection,
    layout: &StorageLayout,
    ensured: &WriteEnsureCache,
) -> Result<()> {
    let registry = registry_table(&layout.table);
    if ensured.covers(&layout.table, layout) {
        return Ok(());
    }
    let _schema = SQLITE_SCHEMA_LOCK.lock().await;
    if ensured.covers(&layout.table, layout) {
        return Ok(());
    }
    match inspect_typed_layout_sqlite(&mut *conn, &layout.table).await? {
        None => {
            ensure_typed_table_sqlite(&mut *conn, layout).await?;
        }
        Some(live) => {
            for f in &layout.fields {
                if live.fields.iter().any(|l| l.name == f.name) {
                    continue;
                }
                if registry {
                    return Err(Error::Validation(format!(
                        "missing column {}.{} — bump Schema.version and run sync_typed_tables_from_registry",
                        layout.table, f.name
                    )));
                }
                let ddl = sqlite_add_column(&layout.table, f)?;
                sqlx::query(sqlx::AssertSqlSafe(ddl))
                    .execute(&mut *conn)
                    .await
                    .map_err(|e| Error::database(e.to_string()))?;
                if f.unique {
                    define_unique_index_column_sqlite(&mut *conn, &layout.table, &f.name).await?;
                } else if f.indexed {
                    define_index_column_sqlite(&mut *conn, &layout.table, &f.name).await?;
                }
            }
        }
    }
    ensured.record(layout);
    Ok(())
}

pub async fn ensure_layout_for_write_postgres(
    conn: &mut sqlx::PgConnection,
    layout: &StorageLayout,
    ensured: &WriteEnsureCache,
) -> Result<()> {
    let registry = registry_table(&layout.table);
    if ensured.covers(&layout.table, layout) {
        return Ok(());
    }
    let _schema = POSTGRES_SCHEMA_LOCK.lock().await;
    if ensured.covers(&layout.table, layout) {
        return Ok(());
    }
    match inspect_typed_layout_postgres(&mut *conn, &layout.table).await? {
        None => {
            ensure_typed_table_postgres(&mut *conn, layout).await?;
        }
        Some(live) => {
            for f in &layout.fields {
                if live.fields.iter().any(|l| l.name == f.name) {
                    continue;
                }
                if registry {
                    return Err(Error::Validation(format!(
                        "missing column {}.{} — bump Schema.version and run sync_typed_tables_from_registry",
                        layout.table, f.name
                    )));
                }
                let ddl = postgres_add_column(&layout.table, f)?;
                sqlx::query(sqlx::AssertSqlSafe(ddl))
                    .execute(&mut *conn)
                    .await
                    .map_err(|e| Error::database(e.to_string()))?;
                if f.unique {
                    define_unique_index_column_postgres(&mut *conn, &layout.table, &f.name).await?;
                } else if f.indexed {
                    define_index_column_postgres(&mut *conn, &layout.table, &f.name).await?;
                }
            }
        }
    }
    ensured.record(layout);
    Ok(())
}

fn column_list(layout: &StorageLayout) -> String {
    layout
        .fields
        .iter()
        .map(|f| quote_sql_ident(&f.name))
        .collect::<Vec<_>>()
        .join(", ")
}

fn placeholders_sqlite(n: usize) -> String {
    (0..n).map(|_| "?").collect::<Vec<_>>().join(", ")
}

fn placeholders_postgres(n: usize) -> String {
    (1..=n)
        .map(|i| format!("${i}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Map a failed typed-row write (SQLite). A unique-index rejection becomes
/// [`Error::unique_violation`], the same error the generated pre-write probe
/// returns, so a writer that loses a race sees the same shape.
fn map_write_err_sqlite(table: &str, e: sqlx::Error) -> Error {
    let field = e
        .as_database_error()
        .filter(|db| db.is_unique_violation())
        .and_then(|db| sqlite_unique_field(table, db.message()).map(str::to_owned));
    match field {
        Some(field) => unique_violation(table, &field),
        None => Error::database(e.to_string()),
    }
}

/// Map a failed typed-row write (Postgres); see [`map_write_err_sqlite`].
fn map_write_err_postgres(table: &str, e: sqlx::Error) -> Error {
    let field = e
        .as_database_error()
        .filter(|db| db.is_unique_violation())
        .and_then(|db| db.constraint())
        .and_then(|constraint| postgres_unique_field(table, constraint).map(str::to_owned));
    match field {
        Some(field) => unique_violation(table, &field),
        None => Error::database(e.to_string()),
    }
}

fn unique_violation(table: &str, field: &str) -> Error {
    valence_core::instrumentation::record_unique_violation(table, field);
    Error::unique_violation(table, field)
}

/// Field named by SQLite's `UNIQUE constraint failed: table.field` message (the
/// first column when the index is composite).
fn sqlite_unique_field<'m>(table: &str, message: &'m str) -> Option<&'m str> {
    let columns = message.strip_prefix("UNIQUE constraint failed: ")?;
    let (message_table, field) = columns.split(", ").next()?.split_once('.')?;
    (message_table == table).then_some(field)
}

/// Field named by a Postgres unique constraint: `valence_unique_<table>_<field>`
/// from [`define_unique_index_column_postgres`], or `<table>_pkey` for `id`.
fn postgres_unique_field<'c>(table: &str, constraint: &'c str) -> Option<&'c str> {
    if constraint.strip_prefix(table) == Some("_pkey") {
        return Some("id");
    }
    constraint
        .strip_prefix("valence_unique_")?
        .strip_prefix(table)?
        .strip_prefix('_')
        .filter(|field| !field.is_empty())
}

/// Insert typed row (SQLite).
pub async fn create_record_typed_sqlite(
    conn: &mut sqlx::SqliteConnection,
    layout: &StorageLayout,
    content: Value,
    ensured: &WriteEnsureCache,
) -> Result<Value> {
    validate_write_types(layout, &content)?;
    ensure_layout_for_write_sqlite(&mut *conn, layout, ensured).await?;
    let mut content = content;
    valence_core::ttl::prepare_create_content_with_capability(
        &layout.table,
        valence_core::ttl::BackendTtlCapability::Deferred,
        &mut content,
    )?;
    // Re-resolve layout after TTL stamp may add expire field.
    let layout = StorageLayout::resolve_for_write(&layout.table, &content)?;
    ensure_layout_for_write_sqlite(&mut *conn, &layout, ensured).await?;

    let (id_opt, fields) = split_record_fields(content);
    let id = id_opt.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());

    let cols = column_list(&layout);
    let ph = placeholders_sqlite(layout.fields.len());
    let q = format!(
        "INSERT INTO {} ({cols}) VALUES ({ph})",
        quote_sql_ident(&layout.table)
    );
    let mut query = sqlx::query(sqlx::AssertSqlSafe(q));
    let mut out_fields = Map::new();
    for f in &layout.fields {
        if f.name == "id" {
            query = query.bind(&id);
            continue;
        }
        let val = fields.get(&f.name).cloned().unwrap_or(Value::Null);
        out_fields.insert(f.name.clone(), val.clone());
        query = bind_sqlite(query, f.storage, &val)?;
    }
    query
        .execute(&mut *conn)
        .await
        .map_err(|e| map_write_err_sqlite(&layout.table, e))?;
    Ok(row_from_columns(&layout.table, &id, out_fields))
}

/// Insert typed row (Postgres).
pub async fn create_record_typed_postgres(
    conn: &mut sqlx::PgConnection,
    layout: &StorageLayout,
    content: Value,
    ensured: &WriteEnsureCache,
) -> Result<Value> {
    validate_write_types(layout, &content)?;
    ensure_layout_for_write_postgres(&mut *conn, layout, ensured).await?;
    let mut content = content;
    valence_core::ttl::prepare_create_content_with_capability(
        &layout.table,
        valence_core::ttl::BackendTtlCapability::Deferred,
        &mut content,
    )?;
    let layout = StorageLayout::resolve_for_write(&layout.table, &content)?;
    ensure_layout_for_write_postgres(&mut *conn, &layout, ensured).await?;

    let (id_opt, fields) = split_record_fields(content);
    let id = id_opt.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());

    let cols = column_list(&layout);
    let ph = placeholders_postgres(layout.fields.len());
    let q = format!(
        "INSERT INTO {} ({cols}) VALUES ({ph})",
        quote_sql_ident(&layout.table)
    );
    let mut query = sqlx::query(sqlx::AssertSqlSafe(q));
    let mut out_fields = Map::new();
    for f in &layout.fields {
        if f.name == "id" {
            query = query.bind(&id);
            continue;
        }
        let val = fields.get(&f.name).cloned().unwrap_or(Value::Null);
        out_fields.insert(f.name.clone(), val.clone());
        query = bind_postgres(query, f.storage, &val)?;
    }
    query
        .execute(&mut *conn)
        .await
        .map_err(|e| map_write_err_postgres(&layout.table, e))?;
    Ok(row_from_columns(&layout.table, &id, out_fields))
}

fn bind_sqlite<'q>(
    query: sqlx::query::Query<'q, sqlx::Sqlite, sqlx::sqlite::SqliteArguments>,
    storage: FieldStorage,
    value: &Value,
) -> Result<sqlx::query::Query<'q, sqlx::Sqlite, sqlx::sqlite::SqliteArguments>> {
    // Match [`validate_write_types`]: stringly decimals/integers coerce before bind.
    let value = coerce_for_storage(storage, value)?;
    if value.is_null() {
        return Ok(query.bind(None::<String>));
    }
    match storage {
        FieldStorage::Integer => {
            let v = value
                .as_i64()
                .ok_or_else(|| Error::Validation(format!("expected integer, got {value}")))?;
            Ok(query.bind(v))
        }
        FieldStorage::Boolean => Ok(query.bind(value.as_bool().unwrap_or(false))),
        FieldStorage::Decimal => {
            let v = value
                .as_f64()
                .ok_or_else(|| Error::Validation(format!("expected decimal, got {value}")))?;
            Ok(query.bind(v))
        }
        FieldStorage::Json | FieldStorage::Currency => {
            let s = serde_json::to_string(&value).map_err(Error::serialization)?;
            Ok(query.bind(s))
        }
        FieldStorage::String | FieldStorage::Date => {
            let s = sql_bind_text(storage, &value)?.unwrap_or_default();
            Ok(query.bind(s))
        }
    }
}

fn bind_postgres<'q>(
    query: sqlx::query::Query<'q, sqlx::Postgres, sqlx::postgres::PgArguments>,
    storage: FieldStorage,
    value: &Value,
) -> Result<sqlx::query::Query<'q, sqlx::Postgres, sqlx::postgres::PgArguments>> {
    let value = coerce_for_storage(storage, value)?;
    if value.is_null() {
        // Postgres types every parameter, so a TEXT null is rejected by BIGINT/BOOLEAN/JSONB columns.
        return Ok(match storage {
            FieldStorage::Integer => query.bind(None::<i64>),
            FieldStorage::Boolean => query.bind(None::<bool>),
            FieldStorage::Decimal => query.bind(None::<f64>),
            FieldStorage::Json | FieldStorage::Currency => query.bind(None::<Value>),
            FieldStorage::String | FieldStorage::Date => query.bind(None::<String>),
        });
    }
    match storage {
        FieldStorage::Integer => {
            let v = value
                .as_i64()
                .ok_or_else(|| Error::Validation(format!("expected integer, got {value}")))?;
            Ok(query.bind(v))
        }
        FieldStorage::Boolean => Ok(query.bind(value.as_bool().unwrap_or(false))),
        FieldStorage::Decimal => {
            let v = value
                .as_f64()
                .ok_or_else(|| Error::Validation(format!("expected decimal, got {value}")))?;
            Ok(query.bind(v))
        }
        FieldStorage::Json | FieldStorage::Currency => Ok(query.bind(value)),
        FieldStorage::String | FieldStorage::Date => {
            let s = sql_bind_text(storage, &value)?.unwrap_or_default();
            Ok(query.bind(s))
        }
    }
}

/// Prefer registry field storage kinds (Json/Currency/DateTime) over PRAGMA TEXT→String.
///
/// Drops the schema's retired columns so their stale values never reach a read.
fn layout_with_registry_storage(table: &str, live: StorageLayout) -> StorageLayout {
    let Ok(reg) = StorageLayout::from_registry_table(table) else {
        return live;
    };
    let mut fields = live.fields;
    fields.retain(|f| !reg.retired.contains(&f.name));
    for f in &mut fields {
        if let Some(rf) = reg.fields.iter().find(|r| r.name == f.name) {
            f.storage = rf.storage;
        }
    }
    StorageLayout {
        table: live.table,
        fields,
        retired: reg.retired,
    }
}

/// Fetch one typed row (SQLite).
pub async fn get_record_typed_sqlite(
    conn: &mut sqlx::SqliteConnection,
    table: &str,
    id: &str,
) -> Result<Option<Value>> {
    assert_safe_table(table)?;
    let layout = match inspect_typed_layout_sqlite(&mut *conn, table).await? {
        Some(l) if !l.fields.is_empty() => layout_with_registry_storage(table, l),
        _ => {
            // Table missing — try registry layout ensure then miss.
            if let Ok(layout) = StorageLayout::from_registry_table(table) {
                ensure_typed_table_sqlite(&mut *conn, &layout).await?;
            }
            return Ok(None);
        }
    };
    let cols = column_list(&layout);
    let q = format!(
        "SELECT {cols} FROM {} WHERE {} = ?",
        quote_sql_ident(table),
        quote_sql_ident("id")
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(q))
        .bind(id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(|e| Error::database(e.to_string()))?;
    Ok(row.map(|r| row_from_sqlx_sqlite(table, &layout, &r)))
}

/// Fetch one typed row (Postgres).
pub async fn get_record_typed_postgres(
    conn: &mut sqlx::PgConnection,
    table: &str,
    id: &str,
) -> Result<Option<Value>> {
    assert_safe_table(table)?;
    let layout = match inspect_typed_layout_postgres(&mut *conn, table).await? {
        Some(l) if !l.fields.is_empty() => layout_with_registry_storage(table, l),
        _ => {
            if let Ok(layout) = StorageLayout::from_registry_table(table) {
                ensure_typed_table_postgres(&mut *conn, &layout).await?;
            }
            return Ok(None);
        }
    };
    let cols = column_list(&layout);
    let q = format!(
        "SELECT {cols} FROM {} WHERE {} = $1",
        quote_sql_ident(table),
        quote_sql_ident("id")
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(q))
        .bind(id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(|e| Error::database(e.to_string()))?;
    Ok(row.map(|r| row_from_sqlx_postgres(table, &layout, &r)))
}

/// One page of typed rows ordered by primary key (SQLite). Missing table → empty.
pub async fn scan_table_typed_sqlite(
    pool: &sqlx::SqlitePool,
    table: &str,
    after: Option<&str>,
    limit: usize,
) -> Result<Vec<Value>> {
    assert_safe_table(table)?;
    let mut conn = acquire(pool).await?;
    let conn = &mut *conn;
    let Some(live) = inspect_typed_layout_sqlite(&mut *conn, table).await? else {
        return Ok(Vec::new());
    };
    if live.fields.is_empty() {
        return Ok(Vec::new());
    }
    let layout = layout_with_registry_storage(table, live);
    let q = format!(
        "SELECT {} FROM {} WHERE (? IS NULL OR {id} > ?) ORDER BY {id} LIMIT ?",
        column_list(&layout),
        quote_sql_ident(table),
        id = quote_sql_ident("id")
    );
    let limit = i64::try_from(limit).unwrap_or(i64::MAX);
    let rows = sqlx::query(sqlx::AssertSqlSafe(q))
        .bind(after)
        .bind(after)
        .bind(limit)
        .fetch_all(&mut *conn)
        .await
        .map_err(|e| Error::database(e.to_string()))?;
    Ok(rows
        .iter()
        .map(|r| row_from_sqlx_sqlite(table, &layout, r))
        .collect())
}

/// One page of typed rows ordered by primary key (Postgres). Missing table → empty.
pub async fn scan_table_typed_postgres(
    pool: &sqlx::PgPool,
    table: &str,
    after: Option<&str>,
    limit: usize,
) -> Result<Vec<Value>> {
    assert_safe_table(table)?;
    let mut conn = acquire(pool).await?;
    let conn = &mut *conn;
    let Some(live) = inspect_typed_layout_postgres(&mut *conn, table).await? else {
        return Ok(Vec::new());
    };
    if live.fields.is_empty() {
        return Ok(Vec::new());
    }
    let layout = layout_with_registry_storage(table, live);
    let q = format!(
        "SELECT {} FROM {} WHERE ($1::text IS NULL OR {id} > $1) ORDER BY {id} LIMIT $2",
        column_list(&layout),
        quote_sql_ident(table),
        id = quote_sql_ident("id")
    );
    let limit = i64::try_from(limit).unwrap_or(i64::MAX);
    let rows = sqlx::query(sqlx::AssertSqlSafe(q))
        .bind(after)
        .bind(limit)
        .fetch_all(&mut *conn)
        .await
        .map_err(|e| Error::database(e.to_string()))?;
    Ok(rows
        .iter()
        .map(|r| row_from_sqlx_postgres(table, &layout, r))
        .collect())
}

fn row_from_sqlx_sqlite(
    table: &str,
    layout: &StorageLayout,
    row: &sqlx::sqlite::SqliteRow,
) -> Value {
    map_select_row_sqlite_with_layout(table, layout, row)
}

fn row_from_sqlx_postgres(
    table: &str,
    layout: &StorageLayout,
    row: &sqlx::postgres::PgRow,
) -> Value {
    map_select_row_postgres_with_layout(table, layout, row)
}

/// Update replaces all non-id columns from content.
pub async fn update_record_typed_sqlite(
    conn: &mut sqlx::SqliteConnection,
    layout: &StorageLayout,
    id: &str,
    content: Value,
    ensured: &WriteEnsureCache,
) -> Result<Value> {
    if get_record_typed_sqlite(&mut *conn, &layout.table, id)
        .await?
        .is_none()
    {
        return Err(Error::NotFound(format!("{}:{id}", layout.table)));
    }
    ensure_layout_for_write_sqlite(&mut *conn, layout, ensured).await?;
    let (_, fields) = split_record_fields(content);
    let data: Vec<&LayoutField> = layout.fields.iter().filter(|f| f.name != "id").collect();
    if data.is_empty() {
        return get_record_typed_sqlite(&mut *conn, &layout.table, id)
            .await?
            .ok_or_else(|| Error::NotFound(format!("{}:{id}", layout.table)));
    }
    let sets = data
        .iter()
        .map(|f| format!("{} = ?", quote_sql_ident(&f.name)))
        .collect::<Vec<_>>()
        .join(", ");
    let q = format!(
        "UPDATE {} SET {sets} WHERE {} = ?",
        quote_sql_ident(&layout.table),
        quote_sql_ident("id")
    );
    let mut query = sqlx::query(sqlx::AssertSqlSafe(q));
    let mut out = Map::new();
    for f in &data {
        let val = fields.get(&f.name).cloned().unwrap_or(Value::Null);
        out.insert(f.name.clone(), val.clone());
        query = bind_sqlite(query, f.storage, &val)?;
    }
    query = query.bind(id);
    query
        .execute(&mut *conn)
        .await
        .map_err(|e| map_write_err_sqlite(&layout.table, e))?;
    Ok(row_from_columns(&layout.table, id, out))
}

pub async fn update_record_typed_postgres(
    conn: &mut sqlx::PgConnection,
    layout: &StorageLayout,
    id: &str,
    content: Value,
    ensured: &WriteEnsureCache,
) -> Result<Value> {
    if get_record_typed_postgres(&mut *conn, &layout.table, id)
        .await?
        .is_none()
    {
        return Err(Error::NotFound(format!("{}:{id}", layout.table)));
    }
    ensure_layout_for_write_postgres(&mut *conn, layout, ensured).await?;
    let (_, fields) = split_record_fields(content);
    let data: Vec<&LayoutField> = layout.fields.iter().filter(|f| f.name != "id").collect();
    if data.is_empty() {
        return get_record_typed_postgres(&mut *conn, &layout.table, id)
            .await?
            .ok_or_else(|| Error::NotFound(format!("{}:{id}", layout.table)));
    }
    let sets = data
        .iter()
        .enumerate()
        .map(|(i, f)| format!("{} = ${}", quote_sql_ident(&f.name), i + 1))
        .collect::<Vec<_>>()
        .join(", ");
    let id_ph = data.len() + 1;
    let q = format!(
        "UPDATE {} SET {sets} WHERE {} = ${id_ph}",
        quote_sql_ident(&layout.table),
        quote_sql_ident("id")
    );
    let mut query = sqlx::query(sqlx::AssertSqlSafe(q));
    let mut out = Map::new();
    for f in &data {
        let val = fields.get(&f.name).cloned().unwrap_or(Value::Null);
        out.insert(f.name.clone(), val.clone());
        query = bind_postgres(query, f.storage, &val)?;
    }
    query = query.bind(id);
    query
        .execute(&mut *conn)
        .await
        .map_err(|e| map_write_err_postgres(&layout.table, e))?;
    Ok(row_from_columns(&layout.table, id, out))
}

/// Sparse atomic partial-column write (SQLite): only patch keys present in
/// `layout.fields` go into the `SET` list, and the full post-write row comes back
/// from the same statement via `RETURNING *` — no internal fetch that a concurrent
/// writer could race against.
pub async fn merge_record_typed_sqlite(
    conn: &mut sqlx::SqliteConnection,
    layout: &StorageLayout,
    id: &str,
    patch: Value,
    ensured: &WriteEnsureCache,
) -> Result<Value> {
    ensure_layout_for_write_sqlite(&mut *conn, layout, ensured).await?;
    let (_, fields) = split_record_fields(patch);
    let data: Vec<&LayoutField> = layout
        .fields
        .iter()
        .filter(|f| f.name != "id" && fields.contains_key(&f.name))
        .collect();
    if data.is_empty() {
        return get_record_typed_sqlite(&mut *conn, &layout.table, id)
            .await?
            .ok_or_else(|| Error::NotFound(format!("{}:{id}", layout.table)));
    }
    let sets = data
        .iter()
        .map(|f| format!("{} = ?", quote_sql_ident(&f.name)))
        .collect::<Vec<_>>()
        .join(", ");
    let q = format!(
        "UPDATE {} SET {sets} WHERE {} = ? RETURNING *",
        quote_sql_ident(&layout.table),
        quote_sql_ident("id")
    );
    let mut query = sqlx::query(sqlx::AssertSqlSafe(q));
    for f in &data {
        let val = fields.get(&f.name).cloned().unwrap_or(Value::Null);
        query = bind_sqlite(query, f.storage, &val)?;
    }
    query = query.bind(id);
    let row = query
        .fetch_optional(&mut *conn)
        .await
        .map_err(|e| map_write_err_sqlite(&layout.table, e))?;
    let Some(row) = row else {
        return Err(Error::NotFound(format!("{}:{id}", layout.table)));
    };
    Ok(row_from_sqlx_sqlite(&layout.table, layout, &row))
}

/// Compare-and-set partial-column write (SQLite).
///
/// Writes `patch` only when the stored `field` column still equals `expected` (`IS`, so `null`
/// matches `null`), in one `UPDATE ... WHERE` statement. `expected` is bound with the column's
/// own storage encoding so it compares against what [`merge_record_typed_sqlite`] wrote.
///
/// # Errors
///
/// [`Error::NotFound`] when the row is absent, [`Error::Conflict`] when `field` holds another
/// value, and [`Error::Validation`] when `field` isn't a column of `layout`.
pub async fn compare_and_merge_record_typed_sqlite(
    conn: &mut sqlx::SqliteConnection,
    layout: &StorageLayout,
    id: &str,
    field: &str,
    expected: &Value,
    patch: Value,
    ensured: &WriteEnsureCache,
) -> Result<Value> {
    let guard = layout
        .fields
        .iter()
        .find(|f| f.name == field && f.name != "id")
        .ok_or_else(|| {
            Error::Validation(format!(
                "{}.{field} is not a column, so it can't guard a compare-and-set",
                layout.table
            ))
        })?;
    ensure_layout_for_write_sqlite(&mut *conn, layout, ensured).await?;
    let (_, fields) = split_record_fields(patch);
    let data: Vec<&LayoutField> = layout
        .fields
        .iter()
        .filter(|f| f.name != "id" && fields.contains_key(&f.name))
        .collect();
    let id_col = quote_sql_ident("id");
    let sets = if data.is_empty() {
        format!("{id_col} = {id_col}")
    } else {
        data.iter()
            .map(|f| format!("{} = ?", quote_sql_ident(&f.name)))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let q = format!(
        "UPDATE {} SET {sets} WHERE {id_col} = ? AND {} IS ? RETURNING *",
        quote_sql_ident(&layout.table),
        quote_sql_ident(&guard.name)
    );
    let mut query = sqlx::query(sqlx::AssertSqlSafe(q));
    for f in &data {
        let val = fields.get(&f.name).cloned().unwrap_or(Value::Null);
        query = bind_sqlite(query, f.storage, &val)?;
    }
    query = query.bind(id);
    query = bind_sqlite(query, guard.storage, expected)?;
    let row = query
        .fetch_optional(&mut *conn)
        .await
        .map_err(|e| map_write_err_sqlite(&layout.table, e))?;
    if let Some(row) = row {
        return Ok(row_from_sqlx_sqlite(&layout.table, layout, &row));
    }
    if get_record_typed_sqlite(&mut *conn, &layout.table, id)
        .await?
        .is_none()
    {
        return Err(Error::NotFound(format!("{}:{id}", layout.table)));
    }
    Err(Error::Conflict(format!(
        "{}:{id}: {field} changed since it was read",
        layout.table
    )))
}

/// Sparse atomic partial-column write (Postgres): see [`merge_record_typed_sqlite`].
pub async fn merge_record_typed_postgres(
    conn: &mut sqlx::PgConnection,
    layout: &StorageLayout,
    id: &str,
    patch: Value,
    ensured: &WriteEnsureCache,
) -> Result<Value> {
    ensure_layout_for_write_postgres(&mut *conn, layout, ensured).await?;
    let (_, fields) = split_record_fields(patch);
    let data: Vec<&LayoutField> = layout
        .fields
        .iter()
        .filter(|f| f.name != "id" && fields.contains_key(&f.name))
        .collect();
    if data.is_empty() {
        return get_record_typed_postgres(&mut *conn, &layout.table, id)
            .await?
            .ok_or_else(|| Error::NotFound(format!("{}:{id}", layout.table)));
    }
    let sets = data
        .iter()
        .enumerate()
        .map(|(i, f)| format!("{} = ${}", quote_sql_ident(&f.name), i + 1))
        .collect::<Vec<_>>()
        .join(", ");
    let id_ph = data.len() + 1;
    let q = format!(
        "UPDATE {} SET {sets} WHERE {} = ${id_ph} RETURNING *",
        quote_sql_ident(&layout.table),
        quote_sql_ident("id")
    );
    let mut query = sqlx::query(sqlx::AssertSqlSafe(q));
    for f in &data {
        let val = fields.get(&f.name).cloned().unwrap_or(Value::Null);
        query = bind_postgres(query, f.storage, &val)?;
    }
    query = query.bind(id);
    let row = query
        .fetch_optional(&mut *conn)
        .await
        .map_err(|e| map_write_err_postgres(&layout.table, e))?;
    let Some(row) = row else {
        return Err(Error::NotFound(format!("{}:{id}", layout.table)));
    };
    Ok(row_from_sqlx_postgres(&layout.table, layout, &row))
}

/// Compare-and-set partial-column write (Postgres), the counterpart of
/// `compare_and_merge_record_typed_sqlite`. The guard uses `IS NOT DISTINCT FROM`, so `null`
/// matches `null`.
///
/// # Errors
///
/// [`Error::NotFound`] when the row is absent, [`Error::Conflict`] when `field` holds another
/// value, and [`Error::Validation`] when `field` isn't a column of `layout`.
pub async fn compare_and_merge_record_typed_postgres(
    conn: &mut sqlx::PgConnection,
    layout: &StorageLayout,
    id: &str,
    field: &str,
    expected: &Value,
    patch: Value,
    ensured: &WriteEnsureCache,
) -> Result<Value> {
    let guard = layout
        .fields
        .iter()
        .find(|f| f.name == field && f.name != "id")
        .ok_or_else(|| {
            Error::Validation(format!(
                "{}.{field} is not a column, so it can't guard a compare-and-set",
                layout.table
            ))
        })?;
    ensure_layout_for_write_postgres(&mut *conn, layout, ensured).await?;
    let (_, fields) = split_record_fields(patch);
    let data: Vec<&LayoutField> = layout
        .fields
        .iter()
        .filter(|f| f.name != "id" && fields.contains_key(&f.name))
        .collect();
    let id_col = quote_sql_ident("id");
    let sets = if data.is_empty() {
        format!("{id_col} = {id_col}")
    } else {
        data.iter()
            .enumerate()
            .map(|(i, f)| format!("{} = ${}", quote_sql_ident(&f.name), i + 1))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let id_ph = data.len() + 1;
    let guard_ph = data.len() + 2;
    let q = format!(
        "UPDATE {} SET {sets} WHERE {id_col} = ${id_ph} AND {} IS NOT DISTINCT FROM ${guard_ph} \
         RETURNING *",
        quote_sql_ident(&layout.table),
        quote_sql_ident(&guard.name)
    );
    let mut query = sqlx::query(sqlx::AssertSqlSafe(q));
    for f in &data {
        let val = fields.get(&f.name).cloned().unwrap_or(Value::Null);
        query = bind_postgres(query, f.storage, &val)?;
    }
    query = query.bind(id);
    query = bind_postgres(query, guard.storage, expected)?;
    let row = query
        .fetch_optional(&mut *conn)
        .await
        .map_err(|e| map_write_err_postgres(&layout.table, e))?;
    if let Some(row) = row {
        return Ok(row_from_sqlx_postgres(&layout.table, layout, &row));
    }
    if get_record_typed_postgres(&mut *conn, &layout.table, id)
        .await?
        .is_none()
    {
        return Err(Error::NotFound(format!("{}:{id}", layout.table)));
    }
    Err(Error::Conflict(format!(
        "{}:{id}: {field} changed since it was read",
        layout.table
    )))
}

/// Look up the column for each filter field of a count guard.
fn guard_columns<'l>(
    layout: &'l StorageLayout,
    filter: &[(String, Value)],
) -> Result<Vec<&'l LayoutField>> {
    filter
        .iter()
        .map(|(field, _)| {
            layout
                .fields
                .iter()
                .find(|f| &f.name == field)
                .ok_or_else(|| {
                    Error::Validation(format!(
                        "{}.{field} is not a column, so it can't filter a count guard",
                        layout.table
                    ))
                })
        })
        .collect()
}

/// Count rows of `table` whose columns equal every `filter` value (SQLite; `null` matches
/// `null`). A table that doesn't exist yet counts zero.
///
/// The batch that calls this opened its transaction with `BEGIN IMMEDIATE`, so no other
/// writer can change the rows between this count and the batch's commit.
///
/// # Errors
///
/// [`Error::Validation`] when a filter field isn't a column of the table.
pub async fn count_matching_typed_sqlite(
    conn: &mut sqlx::SqliteConnection,
    table: &str,
    filter: &[(String, Value)],
) -> Result<u64> {
    assert_safe_table(table)?;
    let Some(live) = inspect_typed_layout_sqlite(&mut *conn, table).await? else {
        return Ok(0);
    };
    if live.fields.is_empty() {
        return Ok(0);
    }
    let layout = layout_with_registry_storage(table, live);
    let columns = guard_columns(&layout, filter)?;
    let mut q = format!("SELECT COUNT(*) FROM {}", quote_sql_ident(table));
    for (i, col) in columns.iter().enumerate() {
        q.push_str(if i == 0 { " WHERE " } else { " AND " });
        q.push_str(&format!("{} IS ?", quote_sql_ident(&col.name)));
    }
    let mut query = sqlx::query(sqlx::AssertSqlSafe(q));
    for (col, (_, value)) in columns.iter().zip(filter) {
        query = bind_sqlite(query, col.storage, value)?;
    }
    let row = query
        .fetch_one(&mut *conn)
        .await
        .map_err(|e| Error::database(e.to_string()))?;
    let n: i64 = row.try_get(0).map_err(|e| Error::database(e.to_string()))?;
    Ok(u64::try_from(n).unwrap_or(0))
}

/// Count rows of `table` whose columns equal every `filter` value (Postgres; `null` matches
/// `null`), locking each counted row `FOR UPDATE` in id order. A table that doesn't exist
/// yet counts zero.
///
/// The locks hold until the transaction ends, so another guarded batch counting the same
/// rows waits, and on resuming skips rows this one deleted and re-checks rows it updated.
/// Locking in id order keeps two such batches from deadlocking each other.
///
/// # Errors
///
/// [`Error::Validation`] when a filter field isn't a column of the table.
pub async fn count_matching_typed_postgres(
    conn: &mut sqlx::PgConnection,
    table: &str,
    filter: &[(String, Value)],
) -> Result<u64> {
    assert_safe_table(table)?;
    let Some(live) = inspect_typed_layout_postgres(&mut *conn, table).await? else {
        return Ok(0);
    };
    if live.fields.is_empty() {
        return Ok(0);
    }
    let layout = layout_with_registry_storage(table, live);
    let columns = guard_columns(&layout, filter)?;
    let id = quote_sql_ident("id");
    let mut q = format!("SELECT {id} FROM {}", quote_sql_ident(table));
    for (i, col) in columns.iter().enumerate() {
        q.push_str(if i == 0 { " WHERE " } else { " AND " });
        q.push_str(&format!(
            "{} IS NOT DISTINCT FROM ${}",
            quote_sql_ident(&col.name),
            i + 1
        ));
    }
    q.push_str(&format!(" ORDER BY {id} FOR UPDATE"));
    let mut query = sqlx::query(sqlx::AssertSqlSafe(q));
    for (col, (_, value)) in columns.iter().zip(filter) {
        query = bind_postgres(query, col.storage, value)?;
    }
    let rows = query
        .fetch_all(&mut *conn)
        .await
        .map_err(|e| Error::database(e.to_string()))?;
    Ok(rows.len() as u64)
}

/// Map a sqlx SQLite row with arbitrary columns into Valence JSON (SELECT *).
///
/// SQLite type affinity lets `try_get::<String>` succeed for INTEGER columns
/// (e.g. unix-millisecond datetimes). Prefer the declared column type so those stay
/// JSON numbers — otherwise `datetime_unix` treats `"1700000000"` as RFC3339 and
/// fails with chrono's "premature end of input".
///
/// When the table is registered, decode cells with [`StorageLayout`] field kinds so
/// JSON/Currency TEXT columns become objects (not opaque strings).
pub fn map_select_row_sqlite(table: &str, row: &sqlx::sqlite::SqliteRow) -> Value {
    use sqlx::TypeInfo;

    if let Ok(layout) = StorageLayout::from_registry_table(table) {
        return map_select_row_sqlite_with_layout(table, &layout, row);
    }

    let cols = row.columns();
    let mut fields = Map::new();
    let mut id = String::new();
    for col in cols {
        let name = col.name();
        if name.eq_ignore_ascii_case("id") {
            id = row.try_get::<String, _>(name).unwrap_or_default();
            continue;
        }
        let type_name = col.type_info().name();
        let upper = type_name.to_ascii_uppercase();
        if upper == "BOOLEAN" {
            if let Ok(b) = row.try_get::<bool, _>(name) {
                fields.insert(name.to_string(), Value::Bool(b));
            } else if let Ok(i) = row.try_get::<i64, _>(name) {
                fields.insert(name.to_string(), Value::Bool(i != 0));
            }
            continue;
        }
        if upper == "INTEGER" || upper == "INT" || upper == "BIGINT" {
            // Prefer i64: sqlx can coerce any integer to bool (nonzero → true), which
            // would destroy unix-millisecond datetimes and other numeric cells.
            if let Ok(i) = row.try_get::<i64, _>(name) {
                fields.insert(name.to_string(), Value::Number(i.into()));
            }
            continue;
        }
        if upper == "REAL" || upper == "FLOAT" || upper == "DOUBLE" {
            if let Ok(f) = row.try_get::<f64, _>(name) {
                if let Some(n) = serde_json::Number::from_f64(f) {
                    fields.insert(name.to_string(), Value::Number(n));
                }
            }
            continue;
        }
        // TEXT / BLOB / unknown: prefer JSON object/array parse, then string.
        if let Ok(s) = row.try_get::<String, _>(name) {
            fields.insert(name.to_string(), decode_sqlite_text_json(&s));
        } else if let Ok(i) = row.try_get::<i64, _>(name) {
            fields.insert(name.to_string(), Value::Number(i.into()));
        } else if let Ok(f) = row.try_get::<f64, _>(name) {
            if let Some(n) = serde_json::Number::from_f64(f) {
                fields.insert(name.to_string(), Value::Number(n));
            }
        } else if let Ok(b) = row.try_get::<bool, _>(name) {
            fields.insert(name.to_string(), Value::Bool(b));
        }
    }
    if id.is_empty() {
        return Value::Object(fields);
    }
    row_from_columns(table, &id, fields)
}

fn decode_sqlite_text_json(s: &str) -> Value {
    match serde_json::from_str::<Value>(s) {
        Ok(Value::String(inner)) => {
            // Double-encoded JSON document stored as a JSON string cell.
            serde_json::from_str(&inner).unwrap_or(Value::String(inner))
        }
        Ok(v) => v,
        Err(_) => Value::String(s.to_string()),
    }
}

fn map_select_row_sqlite_with_layout(
    table: &str,
    layout: &StorageLayout,
    row: &sqlx::sqlite::SqliteRow,
) -> Value {
    let mut fields = Map::new();
    let mut id = String::new();
    for f in &layout.fields {
        if f.name == "id" {
            id = row
                .try_get::<String, _>(f.name.as_str())
                .unwrap_or_default();
            continue;
        }
        let val = match f.storage {
            FieldStorage::Integer => {
                let n: Option<i64> = row.try_get(f.name.as_str()).unwrap_or(None);
                n.map(|x| Value::Number(x.into())).unwrap_or(Value::Null)
            }
            FieldStorage::Boolean => {
                let n: Option<i64> = row.try_get(f.name.as_str()).unwrap_or(None);
                n.map(|x| Value::Bool(x != 0)).unwrap_or(Value::Null)
            }
            FieldStorage::Decimal => {
                let n: Option<f64> = row.try_get(f.name.as_str()).unwrap_or(None);
                n.and_then(serde_json::Number::from_f64)
                    .map(Value::Number)
                    .unwrap_or(Value::Null)
            }
            FieldStorage::Json | FieldStorage::Currency => {
                let s: Option<String> = row.try_get(f.name.as_str()).unwrap_or(None);
                match s.as_deref() {
                    None | Some("") => Value::Null,
                    Some("null") => Value::Null,
                    Some(t) => decode_sqlite_text_json(t),
                }
            }
            FieldStorage::String | FieldStorage::Date => {
                // Keep "" as a string. Mapping empty → Null breaks required `String`
                // fields (e.g. Neutrino audit `error_message`) on read-back.
                let s: Option<String> = row.try_get(f.name.as_str()).unwrap_or(None);
                match s {
                    None => Value::Null,
                    Some(t) => Value::String(t),
                }
            }
        };
        fields.insert(f.name.clone(), val);
    }
    // Include any unexpected SELECT columns (best-effort), never retired ones.
    for col in row.columns() {
        let name = col.name();
        if name.eq_ignore_ascii_case("id")
            || fields.contains_key(name)
            || layout.retired.iter().any(|r| r == name)
        {
            continue;
        }
        if let Ok(s) = row.try_get::<String, _>(name) {
            fields.insert(name.to_string(), decode_sqlite_text_json(&s));
        } else if let Ok(i) = row.try_get::<i64, _>(name) {
            fields.insert(name.to_string(), Value::Number(i.into()));
        }
    }
    if id.is_empty() {
        return Value::Object(fields);
    }
    row_from_columns(table, &id, fields)
}

fn map_select_row_postgres_with_layout(
    table: &str,
    layout: &StorageLayout,
    row: &sqlx::postgres::PgRow,
) -> Value {
    let mut fields = Map::new();
    let mut id = String::new();
    for f in &layout.fields {
        if f.name == "id" {
            id = row
                .try_get::<String, _>(f.name.as_str())
                .unwrap_or_default();
            continue;
        }
        let val = match f.storage {
            FieldStorage::Integer => {
                let n: Option<i64> = row.try_get(f.name.as_str()).ok().flatten();
                n.map(|x| Value::Number(x.into())).unwrap_or(Value::Null)
            }
            FieldStorage::Boolean => {
                let n: Option<bool> = row.try_get(f.name.as_str()).ok().flatten();
                n.map(Value::Bool).unwrap_or(Value::Null)
            }
            FieldStorage::Decimal => {
                let n: Option<f64> = row.try_get(f.name.as_str()).ok().flatten();
                n.and_then(serde_json::Number::from_f64)
                    .map(Value::Number)
                    .unwrap_or(Value::Null)
            }
            FieldStorage::Json | FieldStorage::Currency => {
                let v: Option<Value> = row.try_get(f.name.as_str()).ok().flatten();
                v.unwrap_or(Value::Null)
            }
            FieldStorage::String | FieldStorage::Date => {
                let s: Option<String> = row.try_get(f.name.as_str()).ok().flatten();
                s.map(Value::String).unwrap_or(Value::Null)
            }
        };
        fields.insert(f.name.clone(), val);
    }
    for col in row.columns() {
        let name = col.name();
        if name.eq_ignore_ascii_case("id")
            || fields.contains_key(name)
            || layout.retired.iter().any(|r| r == name)
        {
            continue;
        }
        if let Ok(v) = row.try_get::<Value, _>(name) {
            fields.insert(name.to_string(), v);
        } else if let Ok(s) = row.try_get::<String, _>(name) {
            fields.insert(name.to_string(), Value::String(s));
        } else if let Ok(i) = row.try_get::<i64, _>(name) {
            fields.insert(name.to_string(), Value::Number(i.into()));
        }
    }
    if id.is_empty() {
        return Value::Object(fields);
    }
    row_from_columns(table, &id, fields)
}

pub fn map_select_row_postgres(table: &str, row: &sqlx::postgres::PgRow) -> Value {
    use sqlx::Column;
    if let Ok(layout) = StorageLayout::from_registry_table(table) {
        return map_select_row_postgres_with_layout(table, &layout, row);
    }
    let cols = row.columns();
    let mut fields = Map::new();
    let mut id = String::new();
    for col in cols {
        let name = col.name();
        if name.eq_ignore_ascii_case("id") {
            id = row.try_get::<String, _>(name).unwrap_or_default();
            continue;
        }
        if let Ok(v) = row.try_get::<Value, _>(name) {
            fields.insert(name.to_string(), v);
        } else if let Ok(s) = row.try_get::<String, _>(name) {
            fields.insert(name.to_string(), Value::String(s));
        } else if let Ok(i) = row.try_get::<i64, _>(name) {
            fields.insert(name.to_string(), Value::Number(i.into()));
        } else if let Ok(b) = row.try_get::<bool, _>(name) {
            fields.insert(name.to_string(), Value::Bool(b));
        } else if let Ok(f) = row.try_get::<f64, _>(name) {
            if let Some(n) = serde_json::Number::from_f64(f) {
                fields.insert(name.to_string(), Value::Number(n));
            }
        }
    }
    if id.is_empty() {
        return Value::Object(fields);
    }
    row_from_columns(table, &id, fields)
}

// silence unused import in some cfgs
#[allow(dead_code)]
fn _decode(storage: FieldStorage, raw: Option<&str>, i: Option<i64>) -> Value {
    decode_sql_cell(storage, raw, i)
}

#[cfg(test)]
mod unique_violation_tests {
    use super::{postgres_unique_field, sqlite_unique_field};

    #[test]
    fn sqlite_message_names_field_happy() {
        assert_eq!(
            sqlite_unique_field("tag", "UNIQUE constraint failed: tag.name_key"),
            Some("name_key")
        );
        assert_eq!(
            sqlite_unique_field("tag", "UNIQUE constraint failed: tag.a, tag.b"),
            Some("a")
        );
    }

    #[test]
    fn sqlite_message_other_table_or_shape_sad() {
        assert_eq!(
            sqlite_unique_field("tag", "UNIQUE constraint failed: other.name_key"),
            None
        );
        assert_eq!(
            sqlite_unique_field("tag", "NOT NULL constraint failed: tag.name"),
            None
        );
    }

    #[test]
    fn postgres_constraint_names_field_happy() {
        assert_eq!(
            postgres_unique_field("tag", "valence_unique_tag_name_key"),
            Some("name_key")
        );
        assert_eq!(postgres_unique_field("tag", "tag_pkey"), Some("id"));
    }

    #[test]
    fn postgres_constraint_other_table_or_shape_sad() {
        assert_eq!(
            postgres_unique_field("tag", "valence_unique_other_name_key"),
            None
        );
        assert_eq!(postgres_unique_field("tag", "valence_unique_tag_"), None);
        assert_eq!(postgres_unique_field("tag", "tag_name_idx"), None);
    }
}

#[cfg(test)]
mod compare_and_merge_tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use super::*;

    fn field(name: &str, storage: FieldStorage, primary_key: bool) -> LayoutField {
        LayoutField {
            name: name.into(),
            storage,
            primary_key,
            nullable: !primary_key,
            unique: primary_key,
            indexed: false,
            default: None,
            record_table: None,
        }
    }

    async fn seeded() -> (sqlx::SqlitePool, StorageLayout, WriteEnsureCache) {
        // One connection, so every query sees the same in-memory database.
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("connect");
        let layout = StorageLayout {
            table: "cas_demo".into(),
            fields: vec![
                field("id", FieldStorage::String, true),
                field("version", FieldStorage::Integer, false),
                field("name", FieldStorage::String, false),
                field("lock", FieldStorage::String, false),
            ],
            retired: Vec::new(),
        };
        let ensured = WriteEnsureCache::new();
        create_record_typed_sqlite(
            &mut pool.acquire().await.unwrap(),
            &layout,
            serde_json::json!({"id": {"table": "cas_demo", "id": "r1"}, "version": 1, "name": "a"}),
            &ensured,
        )
        .await
        .expect("seed");
        (pool, layout, ensured)
    }

    #[tokio::test]
    async fn writes_when_guard_matches_happy() {
        let (pool, layout, ensured) = seeded().await;
        let row = compare_and_merge_record_typed_sqlite(
            &mut pool.acquire().await.unwrap(),
            &layout,
            "r1",
            "version",
            &serde_json::json!(1),
            serde_json::json!({"version": 2, "name": "b"}),
            &ensured,
        )
        .await
        .expect("guard matches");
        assert_eq!(row["version"], 2);
        assert_eq!(row["name"], "b");
    }

    #[tokio::test]
    async fn stale_guard_conflicts_and_writes_nothing_sad() {
        let (pool, layout, ensured) = seeded().await;
        let err = compare_and_merge_record_typed_sqlite(
            &mut pool.acquire().await.unwrap(),
            &layout,
            "r1",
            "version",
            &serde_json::json!(0),
            serde_json::json!({"name": "stale"}),
            &ensured,
        )
        .await
        .expect_err("version is 1");
        assert!(matches!(err, Error::Conflict(_)), "{err:?}");
        let row = get_record_typed_sqlite(&mut pool.acquire().await.unwrap(), "cas_demo", "r1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row["name"], "a");
    }

    #[tokio::test]
    async fn null_guard_matches_unset_column_and_missing_row_is_not_found() {
        let (pool, layout, ensured) = seeded().await;
        compare_and_merge_record_typed_sqlite(
            &mut pool.acquire().await.unwrap(),
            &layout,
            "r1",
            "lock",
            &Value::Null,
            serde_json::json!({"lock": "held"}),
            &ensured,
        )
        .await
        .expect("lock was unset");
        let err = compare_and_merge_record_typed_sqlite(
            &mut pool.acquire().await.unwrap(),
            &layout,
            "r1",
            "lock",
            &Value::Null,
            serde_json::json!({"lock": "again"}),
            &ensured,
        )
        .await
        .expect_err("lock is held now");
        assert!(matches!(err, Error::Conflict(_)), "{err:?}");
        let err = compare_and_merge_record_typed_sqlite(
            &mut pool.acquire().await.unwrap(),
            &layout,
            "nope",
            "lock",
            &Value::Null,
            serde_json::json!({"lock": "held"}),
            &ensured,
        )
        .await
        .expect_err("no such row");
        assert!(matches!(err, Error::NotFound(_)), "{err:?}");
    }

    #[tokio::test]
    async fn unknown_guard_column_is_a_validation_error_sad() {
        let (pool, layout, ensured) = seeded().await;
        let err = compare_and_merge_record_typed_sqlite(
            &mut pool.acquire().await.unwrap(),
            &layout,
            "r1",
            "missing",
            &Value::Null,
            serde_json::json!({}),
            &ensured,
        )
        .await
        .expect_err("not a column");
        assert!(matches!(err, Error::Validation(_)), "{err:?}");
    }
}

#[cfg(test)]
mod declared_index_tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use super::declared_index_ddl;
    use valence_core::{IndexFunction, IndexMethod, IndexPart, SchemaIndex};

    fn part(field: &str, function: Option<IndexFunction>, desc: bool) -> IndexPart {
        IndexPart {
            field: field.into(),
            function,
            desc,
        }
    }

    #[test]
    fn composite_desc_and_lower_parts_in_order() {
        let index = SchemaIndex {
            name: "my_files".into(),
            parts: vec![
                part("uploaded_by", None, false),
                part("file_name", Some(IndexFunction::Lower), false),
                part("uploaded_at", None, true),
            ],
            method: IndexMethod::BTree,
        };
        assert_eq!(
            declared_index_ddl("file", &index, false).unwrap().unwrap(),
            r#"CREATE INDEX IF NOT EXISTS "valence_ix_file_my_files" ON "file" ("uploaded_by", lower("file_name"), "uploaded_at" DESC)"#
        );
    }

    #[test]
    fn trigram_needs_the_extension() {
        let index = SchemaIndex {
            name: "name_trgm".into(),
            parts: vec![part("file_name", Some(IndexFunction::Lower), false)],
            method: IndexMethod::Trigram,
        };
        assert!(declared_index_ddl("file", &index, false).unwrap().is_none());
        assert_eq!(
            declared_index_ddl("file", &index, true).unwrap().unwrap(),
            r#"CREATE INDEX IF NOT EXISTS "valence_ix_file_name_trgm" ON "file" USING gin (lower("file_name") gin_trgm_ops)"#
        );
    }

    #[test]
    fn rejects_unsafe_names_and_empty_parts() {
        let mut index = SchemaIndex {
            name: "x".into(),
            parts: vec![part("a\"; drop", None, false)],
            method: IndexMethod::BTree,
        };
        assert!(declared_index_ddl("file", &index, false).is_err());
        index.parts.clear();
        assert!(declared_index_ddl("file", &index, false).is_err());
        index.name = "bad name".into();
        assert!(declared_index_ddl("file", &index, false).is_err());
    }
}
