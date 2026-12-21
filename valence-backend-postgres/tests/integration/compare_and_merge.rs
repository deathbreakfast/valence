//! Compare-and-set on a typed Postgres table (`IS NOT DISTINCT FROM` guard).
//!
//! Skips when `DATABASE_URL` is unset (local CI without Postgres).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    clippy::print_stderr
)]

use serde_json::json;
use valence_backend_postgres::PostgresBackend;
use valence_backend_sql::{compare_and_merge_record_typed_postgres, WriteEnsureCache};
use valence_core::storage_layout::{FieldStorage, LayoutField, StorageLayout};
use valence_core::{DatabaseBackend, Error};

fn field(name: &str, storage: FieldStorage, pk: bool) -> LayoutField {
    LayoutField {
        name: name.into(),
        storage,
        primary_key: pk,
        nullable: !pk,
        unique: pk,
        indexed: false,
        default: None,
        record_table: None,
    }
}

async fn cas(
    backend: &PostgresBackend,
    layout: &StorageLayout,
    ensured: &WriteEnsureCache,
    id: &str,
    field: &str,
    expected: serde_json::Value,
    patch: serde_json::Value,
) -> valence_core::Result<serde_json::Value> {
    let mut conn = backend.pool().acquire().await.expect("conn");
    compare_and_merge_record_typed_postgres(&mut conn, layout, id, field, &expected, patch, ensured)
        .await
}

#[tokio::test]
async fn postgres_compare_and_merge_guards_the_write() {
    let backend = match PostgresBackend::builder().from_env_defaults().build().await {
        Ok(b) => b,
        Err(e) => {
            eprintln!("postgres connect failed: {e} — skipping");
            return;
        }
    };
    let table = format!(
        "cas_typed_{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    let layout = StorageLayout {
        table: table.clone(),
        fields: vec![
            field("id", FieldStorage::String, true),
            field("version", FieldStorage::Integer, false),
            field("name", FieldStorage::String, false),
            field("lock", FieldStorage::String, false),
        ],
        retired: Vec::new(),
    };
    let ensured = WriteEnsureCache::new();
    let cas = |id: &'static str, field: &'static str, expected, patch| {
        cas(&backend, &layout, &ensured, id, field, expected, patch)
    };
    backend.ensure_typed_table(&layout).await.expect("ensure");
    backend
        .create_record(&table, json!({"id": "r1", "version": 1, "name": "a"}))
        .await
        .expect("seed");

    let row = cas(
        "r1",
        "version",
        json!(1),
        json!({"version": 2, "name": "b"}),
    )
    .await
    .expect("guard matches");
    assert_eq!(
        (row["version"].clone(), row["name"].clone()),
        (json!(2), json!("b"))
    );

    let err = cas("r1", "version", json!(1), json!({"name": "stale"}))
        .await
        .expect_err("version moved on");
    assert!(matches!(err, Error::Conflict(_)), "{err:?}");
    let stored = backend.get_record(&table, "r1").await.unwrap().unwrap();
    assert_eq!(stored["name"], "b");

    let err = cas("nope", "version", json!(1), json!({"name": "x"}))
        .await
        .expect_err("no such row");
    assert!(matches!(err, Error::NotFound(_)), "{err:?}");

    let row = cas("r1", "lock", json!(null), json!({"lock": "held"}))
        .await
        .expect("null matches null");
    assert_eq!(row["lock"], "held");
}
