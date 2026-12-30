//! Postgres-specific SQL document operations.

use serde_json::Value;
use sqlx::postgres::PgPool;
use sqlx::{Column, Row};
use valence_core::backend::EdgeRow;
use valence_core::error::{Error, Result};
use valence_core::record_id::RecordId;
use valence_core::storage_layout::StorageLayout;

use crate::json_merge;
use crate::query::prepare_compiled_postgres;
use crate::sqlite_ops::assert_safe_table;
use crate::typed_table::{
    compare_and_merge_record_typed_postgres, create_record_typed_postgres,
    define_unique_index_column_postgres, ensure_layout_for_write_postgres,
    get_record_typed_postgres, map_select_row_postgres, merge_record_typed_postgres,
    update_record_typed_postgres, WriteEnsureCache,
};

pub fn ensure_table_ddl_postgres(table: &str) -> String {
    format!(
        "CREATE TABLE IF NOT EXISTS {} (id TEXT PRIMARY KEY NOT NULL)",
        valence_core::safe_ident::quote_sql_ident(table)
    )
}

pub async fn ensure_edges_postgres(pool: &PgPool) -> Result<()> {
    sqlx::query(sqlx::AssertSqlSafe(
        crate::document::ensure_edges_table_ddl(),
    ))
    .execute(pool)
    .await
    .map_err(|e| Error::database(e.to_string()))?;
    Ok(())
}

pub async fn ensure_table_postgres(conn: &mut sqlx::PgConnection, table: &str) -> Result<()> {
    assert_safe_table(table)?;
    sqlx::query(sqlx::AssertSqlSafe(ensure_table_ddl_postgres(table)))
        .execute(&mut *conn)
        .await
        .map_err(|e| Error::database(e.to_string()))?;
    Ok(())
}

fn bind_pg<'q>(
    query: sqlx::query::Query<'q, sqlx::Postgres, sqlx::postgres::PgArguments>,
    value: &Value,
) -> sqlx::query::Query<'q, sqlx::Postgres, sqlx::postgres::PgArguments> {
    match value {
        Value::Null => query.bind(None::<String>),
        Value::Bool(b) => query.bind(*b),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                query.bind(i)
            } else if let Some(f) = n.as_f64() {
                query.bind(f)
            } else {
                query.bind(n.to_string())
            }
        }
        Value::String(s) => query.bind(s.clone()),
        other => query.bind(other.to_string()),
    }
}

pub async fn execute_select_postgres(
    pool: &PgPool,
    compiled: &valence_core::compiled_query::CompiledQuery,
    default_table: &str,
) -> Result<Vec<Value>> {
    let (sql, params) = prepare_compiled_postgres(compiled)?;
    let mut q = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()));
    for p in &params {
        q = bind_pg(q, p);
    }
    let rows = match q.fetch_all(pool).await {
        Ok(rows) => rows,
        // 42P01 undefined_table: read-only compiled queries on a missing table
        // return empty, matching the sqlite adapter's "no such table" behavior.
        Err(e)
            if e.as_database_error()
                .and_then(|d| d.code())
                .is_some_and(|code| code == "42P01") =>
        {
            return Ok(vec![]);
        }
        // 42703 undefined_column: `define_index` can create the ownership table before any
        // ownership row exists, with only the indexed columns. Until the first write adds
        // the rest it has no rows.
        Err(e)
            if sql.contains("valence_data_ownership")
                && e.as_database_error()
                    .and_then(|d| d.code())
                    .is_some_and(|code| code == "42703") =>
        {
            return Ok(vec![]);
        }
        Err(e) => return Err(Error::database(e.to_string())),
    };

    if sql.to_ascii_uppercase().contains("COUNT(") {
        let count = rows
            .first()
            .and_then(|r| r.try_get::<i64, _>(0).ok())
            .unwrap_or(0);
        return Ok(vec![Value::Number(count.into())]);
    }

    let table = compiled
        .query_string
        .split("FROM")
        .nth(1)
        .and_then(|s| s.split_whitespace().next())
        .unwrap_or(default_table);

    let upper = sql.to_ascii_uppercase();
    if upper.contains("SELECT ID")
        && !upper.contains("SELECT *")
        && rows
            .first()
            .map(|r| r.columns().len() == 1)
            .unwrap_or(false)
    {
        return Ok(rows
            .iter()
            .filter_map(|r| r.try_get::<String, _>(0).ok())
            .map(|id| serde_json::json!({ "id": id }))
            .collect());
    }

    Ok(rows
        .iter()
        .map(|r| map_select_row_postgres(table, r))
        .collect())
}

pub async fn get_record_postgres(
    conn: &mut sqlx::PgConnection,
    table: &str,
    id: &str,
) -> Result<Option<Value>> {
    get_record_typed_postgres(&mut *conn, table, id).await
}

pub async fn create_record_postgres(
    conn: &mut sqlx::PgConnection,
    table: &str,
    content: Value,
    ensured: &WriteEnsureCache,
) -> Result<Value> {
    let layout = StorageLayout::resolve_for_write(table, &content)?;
    create_record_typed_postgres(&mut *conn, &layout, content, ensured).await
}

pub async fn update_record_postgres(
    conn: &mut sqlx::PgConnection,
    table: &str,
    id: &str,
    content: Value,
    ensured: &WriteEnsureCache,
) -> Result<Value> {
    let layout = StorageLayout::resolve_for_write(table, &content)?;
    update_record_typed_postgres(&mut *conn, &layout, id, content, ensured).await
}

pub async fn merge_record_postgres(
    conn: &mut sqlx::PgConnection,
    table: &str,
    id: &str,
    patch: Value,
    ensured: &WriteEnsureCache,
) -> Result<Value> {
    if valence_core::schema::SchemaRegistry::global()
        .get_full_schema(table)
        .is_none()
    {
        // No schema registered for this table: `StorageLayout::resolve_for_write`
        // would build a layout from the sparse patch's own keys only
        // (`from_content_keys`), which could miss real columns the row actually
        // has. Fall back to the old fetch-then-full-update path for this case —
        // registered tables (the real Model CRUD path) skip this branch entirely
        // and get the atomic sparse write below.
        let existing = get_record_postgres(&mut *conn, table, id)
            .await?
            .ok_or_else(|| Error::NotFound(format!("{table}:{id}")))?;
        let mut base = existing.as_object().cloned().unwrap_or_default();
        base.remove("id");
        if let Some(patch_obj) = patch.as_object() {
            json_merge(&mut base, patch_obj);
        }
        return update_record_postgres(&mut *conn, table, id, Value::Object(base), ensured).await;
    }
    let layout = StorageLayout::resolve_for_write(table, &patch)?;
    merge_record_typed_postgres(&mut *conn, &layout, id, patch, ensured).await
}

/// Compare-and-set merge on a table with a registered schema (Postgres).
///
/// # Errors
///
/// [`Error::Validation`] when `table` has no registered schema (its columns aren't known, so
/// the guard can't be checked in one statement); otherwise see
/// the typed `compare_and_merge_record_typed_postgres` (`NotFound`, `Conflict`, `Validation`).
pub async fn compare_and_merge_record_postgres(
    conn: &mut sqlx::PgConnection,
    table: &str,
    id: &str,
    field: &str,
    expected: &Value,
    patch: Value,
    ensured: &WriteEnsureCache,
) -> Result<Value> {
    if valence_core::schema::SchemaRegistry::global()
        .get_full_schema(table)
        .is_none()
    {
        return Err(Error::Validation(format!(
            "compare_and_merge_record needs a registered schema for {table}"
        )));
    }
    let layout = StorageLayout::resolve_for_write(table, &patch)?;
    compare_and_merge_record_typed_postgres(
        &mut *conn, &layout, id, field, expected, patch, ensured,
    )
    .await
}

pub async fn delete_record_postgres(
    conn: &mut sqlx::PgConnection,
    table: &str,
    id: &str,
) -> Result<()> {
    assert_safe_table(table)?;
    let q = format!(
        "DELETE FROM {} WHERE id = $1",
        valence_core::safe_ident::quote_sql_ident(table)
    );
    sqlx::query(sqlx::AssertSqlSafe(q))
        .bind(id)
        .execute(&mut *conn)
        .await
        .map_err(|e| Error::database(e.to_string()))?;
    Ok(())
}

pub async fn relate_edge_postgres(
    pool: &PgPool,
    from: &RecordId,
    edge_table: &str,
    to: &RecordId,
) -> Result<()> {
    ensure_edges_postgres(pool).await?;
    sqlx::query(
        "INSERT INTO valence_edges (from_table, from_id, edge_type, to_table, to_id) \
         VALUES ($1, $2, $3, $4, $5) ON CONFLICT DO NOTHING",
    )
    .bind(from.table())
    .bind(from.id())
    .bind(edge_table)
    .bind(to.table())
    .bind(to.id())
    .execute(pool)
    .await
    .map_err(|e| Error::database(e.to_string()))?;
    Ok(())
}

pub async fn unrelate_edge_postgres(
    pool: &PgPool,
    from: &RecordId,
    edge_table: &str,
    to: &RecordId,
) -> Result<()> {
    sqlx::query(
        "DELETE FROM valence_edges WHERE from_table = $1 AND from_id = $2 AND edge_type = $3 \
         AND to_table = $4 AND to_id = $5",
    )
    .bind(from.table())
    .bind(from.id())
    .bind(edge_table)
    .bind(to.table())
    .bind(to.id())
    .execute(pool)
    .await
    .map_err(|e| Error::database(e.to_string()))?;
    Ok(())
}

pub async fn get_edge_targets_postgres(
    pool: &PgPool,
    from: &RecordId,
    edge_table: &str,
) -> Result<Vec<RecordId>> {
    let rows = sqlx::query(
        "SELECT to_table, to_id FROM valence_edges \
         WHERE from_table = $1 AND from_id = $2 AND edge_type = $3",
    )
    .bind(from.table())
    .bind(from.id())
    .bind(edge_table)
    .fetch_all(pool)
    .await
    .map_err(|e| Error::database(e.to_string()))?;
    Ok(rows
        .iter()
        .map(|r| RecordId::new(r.get::<String, _>(0), r.get::<String, _>(1)))
        .collect())
}

/// Targets of every source in `from`, one list per source in order.
///
/// Reads each source table's ids in chunks of [`crate::edges::EDGE_TARGETS_CHUNK`].
pub async fn get_edge_targets_many_postgres(
    pool: &PgPool,
    from: &[RecordId],
    edge_table: &str,
) -> Result<Vec<Vec<RecordId>>> {
    let mut collected = crate::edges::EdgeTargetsCollector::new(from);
    for (table, ids) in crate::edges::edge_target_chunks(from) {
        let sql = crate::edges::get_edge_targets_many_sql(ids.len(), true);
        // Only placeholders are interpolated; every value is bound.
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
            .bind(edge_table)
            .bind(&table);
        for id in &ids {
            query = query.bind(id);
        }
        let rows = query
            .fetch_all(pool)
            .await
            .map_err(|e| Error::database(e.to_string()))?;
        for r in &rows {
            collected.push(
                &table,
                r.get::<String, _>(0),
                RecordId::new(r.get::<String, _>(1), r.get::<String, _>(2)),
            );
        }
    }
    Ok(collected.finish())
}

pub async fn get_edge_sources_postgres(
    pool: &PgPool,
    to: &RecordId,
    edge_table: &str,
) -> Result<Vec<RecordId>> {
    let rows = sqlx::query(
        "SELECT from_table, from_id FROM valence_edges \
         WHERE to_table = $1 AND to_id = $2 AND edge_type = $3",
    )
    .bind(to.table())
    .bind(to.id())
    .bind(edge_table)
    .fetch_all(pool)
    .await
    .map_err(|e| Error::database(e.to_string()))?;
    Ok(rows
        .iter()
        .map(|r| RecordId::new(r.get::<String, _>(0), r.get::<String, _>(1)))
        .collect())
}

pub async fn scan_edges_postgres(
    pool: &PgPool,
    edge_type: Option<&str>,
    after: Option<&EdgeRow>,
    limit: usize,
) -> Result<Vec<EdgeRow>> {
    ensure_edges_postgres(pool).await?;
    let limit = i64::try_from(limit).unwrap_or(i64::MAX);
    let rows = sqlx::query(crate::edges::scan_edges_postgres_sql())
        .bind(edge_type)
        .bind(after.is_some())
        .bind(after.map_or("", |a| a.from.table()))
        .bind(after.map_or("", |a| a.from.id()))
        .bind(after.map_or("", |a| a.edge_type.as_str()))
        .bind(after.map_or("", |a| a.to.table()))
        .bind(after.map_or("", |a| a.to.id()))
        .bind(limit)
        .fetch_all(pool)
        .await
        .map_err(|e| Error::database(e.to_string()))?;
    Ok(rows
        .iter()
        .map(|r| EdgeRow {
            from: RecordId::new(r.get::<String, _>(0), r.get::<String, _>(1)),
            edge_type: r.get::<String, _>(2),
            to: RecordId::new(r.get::<String, _>(3), r.get::<String, _>(4)),
        })
        .collect())
}

pub async fn define_unique_index_postgres(
    pool: &PgPool,
    table: &str,
    field: &str,
    ensured: &WriteEnsureCache,
) -> Result<()> {
    let mut conn = crate::typed_table::acquire(pool).await?;
    let conn = &mut *conn;
    assert_safe_table(table)?;
    valence_core::safe_ident::assert_safe_ident(field)?;
    if let Ok(layout) = StorageLayout::from_registry_table(table) {
        ensure_layout_for_write_postgres(&mut *conn, &layout, ensured).await?;
    } else {
        ensure_table_postgres(&mut *conn, table).await?;
        let layout = StorageLayout {
            table: table.to_string(),
            fields: vec![
                valence_core::storage_layout::LayoutField {
                    name: "id".into(),
                    storage: valence_core::storage_layout::FieldStorage::String,
                    primary_key: true,
                    nullable: false,
                    unique: true,
                    indexed: false,
                    default: None,
                    record_table: None,
                },
                valence_core::storage_layout::LayoutField {
                    name: field.to_string(),
                    storage: valence_core::storage_layout::FieldStorage::String,
                    primary_key: false,
                    nullable: true,
                    unique: true,
                    indexed: false,
                    default: None,
                    record_table: None,
                },
            ],
            retired: Vec::new(),
        };
        ensure_layout_for_write_postgres(&mut *conn, &layout, ensured).await?;
    }
    define_unique_index_column_postgres(&mut *conn, table, field).await
}

/// Idempotent non-unique index over `fields`, adding the columns first when the table
/// has no registry layout yet.
pub async fn define_index_postgres(
    pool: &PgPool,
    table: &str,
    fields: &[&str],
    ensured: &WriteEnsureCache,
) -> Result<()> {
    let mut conn = crate::typed_table::acquire(pool).await?;
    let conn = &mut *conn;
    let q = crate::sqlite_ops::composite_index_ddl(table, fields)?;
    if let Ok(layout) = StorageLayout::from_registry_table(table) {
        ensure_layout_for_write_postgres(&mut *conn, &layout, ensured).await?;
    } else {
        let layout = crate::sqlite_ops::adhoc_index_layout(table, fields);
        ensure_layout_for_write_postgres(&mut *conn, &layout, ensured).await?;
    }
    sqlx::query(sqlx::AssertSqlSafe(q))
        .execute(&mut *conn)
        .await
        .map_err(|e| Error::database(e.to_string()))?;
    Ok(())
}

/// Idempotent non-unique index on `__valence_expire_at` for platform TTL sweep discovery.
pub async fn apply_ttl_policy_postgres(
    pool: &PgPool,
    table: &str,
    _policy: &valence_core::ttl::SchemaTtlPolicy,
    ensured: &WriteEnsureCache,
) -> Result<()> {
    let mut conn = crate::typed_table::acquire(pool).await?;
    let conn = &mut *conn;
    assert_safe_table(table)?;
    if let Ok(layout) = StorageLayout::from_registry_table(table) {
        ensure_layout_for_write_postgres(&mut *conn, &layout, ensured).await?;
    } else {
        ensure_table_postgres(&mut *conn, table).await?;
        let field = valence_core::ttl::EXPIRE_AT_FIELD;
        let layout = StorageLayout {
            table: table.to_string(),
            fields: vec![
                valence_core::storage_layout::LayoutField {
                    name: "id".into(),
                    storage: valence_core::storage_layout::FieldStorage::String,
                    primary_key: true,
                    nullable: false,
                    unique: true,
                    indexed: false,
                    default: None,
                    record_table: None,
                },
                valence_core::storage_layout::LayoutField {
                    name: field.to_string(),
                    storage: valence_core::storage_layout::FieldStorage::String,
                    primary_key: false,
                    nullable: true,
                    unique: false,
                    indexed: true,
                    default: None,
                    record_table: None,
                },
            ],
            retired: Vec::new(),
        };
        ensure_layout_for_write_postgres(&mut *conn, &layout, ensured).await?;
    }
    let field = valence_core::ttl::EXPIRE_AT_FIELD;
    valence_core::safe_ident::assert_safe_ident(field)?;
    let idx = format!("valence_ttl_expire_at_{table}");
    let q = format!(
        "CREATE INDEX IF NOT EXISTS {idx} ON {} ({field})",
        valence_core::safe_ident::quote_sql_ident(table)
    );
    sqlx::query(sqlx::AssertSqlSafe(q))
        .execute(&mut *conn)
        .await
        .map_err(|e| Error::database(e.to_string()))?;
    Ok(())
}
