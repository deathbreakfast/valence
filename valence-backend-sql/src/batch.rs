//! All-or-nothing write batches for SQLite and Postgres (`DatabaseBackend::apply_batch`).

use serde_json::Value;
use valence_core::backend::WriteOp;
use valence_core::error::{Error, Result};

use crate::postgres_ops::{
    compare_and_merge_record_postgres, create_record_postgres, delete_record_postgres,
    get_record_postgres, merge_record_postgres, update_record_postgres,
};
use crate::sqlite_ops::{
    compare_and_merge_record_sqlite, create_record_sqlite, delete_record_sqlite, get_record_sqlite,
    merge_record_sqlite, update_record_sqlite,
};
use crate::typed_table::{
    count_matching_typed_postgres, count_matching_typed_sqlite, WriteEnsureCache,
};

/// Content for an upsert that turns into a create: the explicit id stamped in.
fn with_record_id(table: &str, id: &str, content: Value) -> Value {
    let mut content = content;
    if let Some(obj) = content.as_object_mut() {
        obj.insert("id".into(), serde_json::json!({ "table": table, "id": id }));
    }
    content
}

/// Fail with [`Error::PreconditionFailed`] when a count guard found too few rows.
fn require_at_least(table: &str, matching: u64, at_least: u64) -> Result<Value> {
    if matching < at_least {
        return Err(Error::PreconditionFailed(format!(
            "{table}: {matching} matching rows, at least {at_least} required"
        )));
    }
    Ok(Value::Null)
}

/// Apply `ops` in one SQLite transaction; returns one row per op (`Null` for deletes and
/// count guards).
///
/// Each op behaves like the matching single-row backend method. When any op fails the
/// transaction rolls back and nothing is visible. Layout DDL a write needs runs inside the
/// transaction; `ensured` learns about it only after commit.
///
/// The transaction opens with `BEGIN IMMEDIATE`, taking the database write lock before the
/// first op. A concurrent batch waits for it (up to the pool's busy timeout) instead of
/// failing when it tries to upgrade a read, and a [`WriteOp::RequireCount`] guard sees no
/// other writer between its count and the commit.
pub async fn apply_batch_sqlite(
    pool: &sqlx::SqlitePool,
    ops: Vec<WriteOp>,
    ensured: &WriteEnsureCache,
) -> Result<Vec<Value>> {
    if ops.is_empty() {
        return Ok(Vec::new());
    }
    let staged = ensured.snapshot();
    let mut tx = pool
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(|e| Error::database(e.to_string()))?;
    let mut results = Vec::with_capacity(ops.len());
    for op in ops {
        let row = match op {
            WriteOp::RequireCount {
                table,
                filter,
                at_least,
            } => {
                let n = count_matching_typed_sqlite(&mut tx, &table, &filter).await?;
                require_at_least(&table, n, at_least)?
            }
            WriteOp::Create { table, content } => {
                create_record_sqlite(&mut tx, &table, content, &staged).await?
            }
            WriteOp::Update { table, id, content } => {
                update_record_sqlite(&mut tx, &table, &id, content, &staged).await?
            }
            WriteOp::Merge { table, id, patch } => {
                merge_record_sqlite(&mut tx, &table, &id, patch, &staged).await?
            }
            WriteOp::Upsert { table, id, content } => {
                if get_record_sqlite(&mut tx, &table, &id).await?.is_some() {
                    update_record_sqlite(&mut tx, &table, &id, content, &staged).await?
                } else {
                    let content = with_record_id(&table, &id, content);
                    create_record_sqlite(&mut tx, &table, content, &staged).await?
                }
            }
            WriteOp::Delete { table, id } => {
                delete_record_sqlite(&mut tx, &table, &id).await?;
                Value::Null
            }
            WriteOp::CompareAndMerge {
                table,
                id,
                field,
                expected,
                patch,
            } => {
                compare_and_merge_record_sqlite(
                    &mut tx, &table, &id, &field, &expected, patch, &staged,
                )
                .await?
            }
        };
        results.push(row);
    }
    tx.commit()
        .await
        .map_err(|e| Error::database(e.to_string()))?;
    ensured.merge_from(&staged);
    Ok(results)
}

/// Apply `ops` in one Postgres transaction; same contract as [`apply_batch_sqlite`].
///
/// The transaction runs at the default READ COMMITTED level. A [`WriteOp::RequireCount`]
/// guard locks every row it counts `FOR UPDATE`, so a concurrent batch guarding the same
/// rows waits for this one and then counts what it left behind.
pub async fn apply_batch_postgres(
    pool: &sqlx::PgPool,
    ops: Vec<WriteOp>,
    ensured: &WriteEnsureCache,
) -> Result<Vec<Value>> {
    if ops.is_empty() {
        return Ok(Vec::new());
    }
    let staged = ensured.snapshot();
    let mut tx = pool
        .begin()
        .await
        .map_err(|e| Error::database(e.to_string()))?;
    let mut results = Vec::with_capacity(ops.len());
    for op in ops {
        let row = match op {
            WriteOp::RequireCount {
                table,
                filter,
                at_least,
            } => {
                let n = count_matching_typed_postgres(&mut tx, &table, &filter).await?;
                require_at_least(&table, n, at_least)?
            }
            WriteOp::Create { table, content } => {
                create_record_postgres(&mut tx, &table, content, &staged).await?
            }
            WriteOp::Update { table, id, content } => {
                update_record_postgres(&mut tx, &table, &id, content, &staged).await?
            }
            WriteOp::Merge { table, id, patch } => {
                merge_record_postgres(&mut tx, &table, &id, patch, &staged).await?
            }
            WriteOp::Upsert { table, id, content } => {
                if get_record_postgres(&mut tx, &table, &id).await?.is_some() {
                    update_record_postgres(&mut tx, &table, &id, content, &staged).await?
                } else {
                    let content = with_record_id(&table, &id, content);
                    create_record_postgres(&mut tx, &table, content, &staged).await?
                }
            }
            WriteOp::Delete { table, id } => {
                delete_record_postgres(&mut tx, &table, &id).await?;
                Value::Null
            }
            WriteOp::CompareAndMerge {
                table,
                id,
                field,
                expected,
                patch,
            } => {
                compare_and_merge_record_postgres(
                    &mut tx, &table, &id, &field, &expected, patch, &staged,
                )
                .await?
            }
        };
        results.push(row);
    }
    tx.commit()
        .await
        .map_err(|e| Error::database(e.to_string()))?;
    ensured.merge_from(&staged);
    Ok(results)
}
