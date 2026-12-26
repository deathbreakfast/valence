//! Boot sync relaxes `NOT NULL` on SQLite by rebuilding the table.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use sqlx::Row;
use valence_backend_sql::sync_typed_table_sqlite;
use valence_backend_sqlite::SqliteBackend;
use valence_core::storage_layout::{FieldStorage, LayoutField, StorageLayout};
use valence_core::DatabaseBackend;

fn field(name: &str, nullable: bool, unique: bool, indexed: bool) -> LayoutField {
    LayoutField {
        name: name.into(),
        storage: FieldStorage::String,
        primary_key: name == "id",
        nullable,
        unique: unique || name == "id",
        indexed,
        default: None,
        record_table: None,
    }
}

/// `id, code (unique), owner (NOT NULL, indexed), note`.
fn layout(table: &str, owner_nullable: bool, extra: Option<LayoutField>) -> StorageLayout {
    let mut fields = vec![
        field("id", false, true, false),
        field("code", true, true, false),
        field("owner", owner_nullable, false, true),
        field("note", true, false, false),
    ];
    fields.extend(extra);
    StorageLayout {
        table: table.into(),
        fields,
        retired: Vec::new(),
    }
}

async fn table_info(backend: &SqliteBackend, table: &str) -> Vec<(String, bool)> {
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "PRAGMA table_info(\"{table}\")"
    )))
    .fetch_all(backend.pool())
    .await
    .expect("pragma")
    .iter()
    .map(|r| (r.get::<String, _>("name"), r.get::<i64, _>("notnull") != 0))
    .collect()
}

async fn index_names(backend: &SqliteBackend, table: &str) -> Vec<String> {
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "PRAGMA index_list(\"{table}\")"
    )))
    .fetch_all(backend.pool())
    .await
    .expect("index_list")
    .iter()
    .map(|r| r.get::<String, _>("name"))
    .collect()
}

async fn exec(backend: &SqliteBackend, sql: &str) -> Result<(), sqlx::Error> {
    sqlx::query(sqlx::AssertSqlSafe(sql.to_string()))
        .execute(backend.pool())
        .await
        .map(|_| ())
}

#[tokio::test]
async fn relax_not_null_rebuilds_and_keeps_rows_happy() {
    let table = "relax_not_null_demo";
    let backend = SqliteBackend::connect_memory().await.expect("connect");
    backend
        .ensure_typed_table(&layout(table, false, None))
        .await
        .expect("ensure v1");
    exec(
        &backend,
        &format!(
            "INSERT INTO \"{table}\" (id, code, owner, note) VALUES ('r1', 'c1', 'team1', 'n1')"
        ),
    )
    .await
    .expect("seed r1");
    exec(
        &backend,
        &format!("INSERT INTO \"{table}\" (id, code) VALUES ('r0', 'c0')"),
    )
    .await
    .expect_err("owner is NOT NULL before the sync");

    // v2: owner turns nullable and a new nullable column arrives in the same sync.
    let v2 = layout(table, true, Some(field("org", true, false, false)));
    sync_typed_table_sqlite(backend.pool(), &v2)
        .await
        .expect("sync relaxes owner");

    let info = table_info(&backend, table).await;
    let names: Vec<&str> = info.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(
        names,
        ["id", "code", "owner", "note", "org"],
        "column order kept"
    );
    assert!(
        info.iter().all(|(n, notnull)| n == "id" || !notnull),
        "{info:?}"
    );

    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT code, owner, note FROM \"{table}\" WHERE id = 'r1'"
    )))
    .fetch_one(backend.pool())
    .await
    .expect("r1 survives");
    assert_eq!(row.get::<String, _>("code"), "c1");
    assert_eq!(row.get::<String, _>("owner"), "team1");
    assert_eq!(row.get::<String, _>("note"), "n1");

    exec(
        &backend,
        &format!("INSERT INTO \"{table}\" (id, code, org) VALUES ('r2', 'c2', 'org1')"),
    )
    .await
    .expect("a row with no owner inserts after the rebuild");

    let indexes = index_names(&backend, table).await;
    assert!(
        indexes.contains(&format!("valence_unique_{table}_code")),
        "{indexes:?}"
    );
    assert!(
        indexes.contains(&format!("valence_idx_{table}_owner")),
        "{indexes:?}"
    );
    exec(
        &backend,
        &format!("INSERT INTO \"{table}\" (id, code) VALUES ('r3', 'c1')"),
    )
    .await
    .expect_err("the unique index on code is back");

    // A second sync finds nothing to do.
    sync_typed_table_sqlite(backend.pool(), &v2)
        .await
        .expect("idempotent");
    let scratch: Vec<String> = sqlx::query(
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name LIKE '%__valence_rebuild'",
    )
    .fetch_all(backend.pool())
    .await
    .expect("sqlite_master")
    .iter()
    .map(|r| r.get::<String, _>("name"))
    .collect();
    assert!(scratch.is_empty(), "{scratch:?}");
}

#[tokio::test]
async fn set_not_null_still_refused_sad() {
    let table = "tighten_not_null_demo";
    let backend = SqliteBackend::connect_memory().await.expect("connect");
    backend
        .ensure_typed_table(&layout(table, true, None))
        .await
        .expect("ensure v1");
    exec(
        &backend,
        &format!("INSERT INTO \"{table}\" (id, code) VALUES ('r1', 'c1')"),
    )
    .await
    .expect("seed a row with no owner");

    let err = sync_typed_table_sqlite(backend.pool(), &layout(table, false, None))
        .await
        .expect_err("owner cannot turn NOT NULL on SQLite");
    assert!(err.to_string().contains("nullability"), "{err}");
    let info = table_info(&backend, table).await;
    assert!(info.iter().any(|(n, notnull)| n == "owner" && !notnull));
}
