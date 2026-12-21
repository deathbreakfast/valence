//! Shared contract for `DatabaseBackend::compare_and_merge_record` on engines that guard
//! without a registered schema (mem, MongoDB, Redis, SurrealDB, IndraDB).

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::json;
use valence_core::backend::DatabaseBackend;
use valence_core::{Error, Result};

/// Check that a compare-and-set writes only while the guard matches.
///
/// Covers a matching guard, a stale guard (`Conflict`, nothing written), a missing row
/// (`NotFound`) and `null` matching a field the row doesn't have. Uses a fresh table name,
/// so shared databases can be reused across runs.
///
/// # Errors
///
/// Returns the backend error from setup or from a write expected to succeed; assertion
/// failures panic.
pub async fn run_compare_and_merge_contract(backend: Arc<dyn DatabaseBackend>) -> Result<()> {
    let backend = backend.as_ref();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let table = format!("cas_contract_{nanos}");
    backend
        .create_record(&table, json!({"id": "r1", "version": 1, "name": "a"}))
        .await?;

    let row = backend
        .compare_and_merge_record(
            &table,
            "r1",
            "version",
            &json!(1),
            json!({"version": 2, "name": "b"}),
        )
        .await?;
    assert_eq!(
        (row["version"].clone(), row["name"].clone()),
        (json!(2), json!("b"))
    );

    let err = backend
        .compare_and_merge_record(&table, "r1", "version", &json!(1), json!({"name": "stale"}))
        .await
        .expect_err("version moved on to 2");
    assert!(matches!(err, Error::Conflict(_)), "got {err:?}");
    let stored = backend.get_record(&table, "r1").await?.expect("r1");
    assert_eq!(stored["name"], "b", "a failed guard writes nothing");

    let err = backend
        .compare_and_merge_record(
            &table,
            "missing",
            "version",
            &json!(1),
            json!({"name": "x"}),
        )
        .await
        .expect_err("no such row");
    assert!(matches!(err, Error::NotFound(_)), "got {err:?}");

    let row = backend
        .compare_and_merge_record(&table, "r1", "lock", &json!(null), json!({"lock": "held"}))
        .await?;
    assert_eq!(row["lock"], "held", "null matches a missing field");
    let err = backend
        .compare_and_merge_record(&table, "r1", "lock", &json!(null), json!({"lock": "again"}))
        .await
        .expect_err("lock is now set");
    assert!(matches!(err, Error::Conflict(_)), "got {err:?}");
    Ok(())
}
