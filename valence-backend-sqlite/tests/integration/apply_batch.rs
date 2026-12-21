//! `apply_batch` on SQLite commits every write or none, through `Valence` too.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;

use serde_json::json;
use valence_backend_sqlite::SqliteBackend;
use valence_core::{DatabaseBackend, Valence, WriteOp};
use valence_testkit::run_apply_batch_contract;

#[tokio::test]
async fn sqlite_memory_apply_batch_contract() {
    // The in-memory pool has one connection: every op in the batch must reuse the
    // transaction's connection or this hangs.
    let backend = SqliteBackend::connect_memory().await.expect("connect");
    run_apply_batch_contract(Arc::new(backend))
        .await
        .expect("apply_batch contract");
}

#[tokio::test]
async fn sqlite_file_apply_batch_contract() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("batch.db");
    let backend = SqliteBackend::connect(path.to_str().expect("utf-8 path"))
        .await
        .expect("connect");
    run_apply_batch_contract(Arc::new(backend))
        .await
        .expect("apply_batch contract");
}

#[tokio::test]
async fn valence_apply_batch_routes_to_sqlite() {
    let backend = Arc::new(SqliteBackend::connect_memory().await.expect("connect"));
    let valence = Valence::builder()
        .add_backend("default", backend.clone())
        .build()
        .expect("build");
    let rows = valence
        .apply_batch(vec![
            WriteOp::Create {
                table: "batch_routed".into(),
                content: json!({"id": "v1", "n": 1}),
            },
            WriteOp::Create {
                table: "batch_routed".into(),
                content: json!({"id": "v2", "n": 2}),
            },
        ])
        .await
        .expect("batch through Valence");
    assert_eq!(rows.len(), 2);
    assert!(backend
        .get_record("batch_routed", "v2")
        .await
        .unwrap()
        .is_some());
}

#[tokio::test]
async fn sqlite_memory_require_count_contract() {
    let backend = SqliteBackend::connect_memory().await.expect("connect");
    valence_testkit::run_require_count_contract(Arc::new(backend))
        .await
        .expect("require-count contract");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sqlite_memory_concurrent_last_lead_step_downs() {
    let backend = SqliteBackend::connect_memory().await.expect("connect");
    valence_testkit::run_require_count_race_contract(Arc::new(backend))
        .await
        .expect("race contract");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sqlite_file_count_guard_and_concurrent_step_downs() {
    // A file database (WAL) gives the pool several connections, so the two step-downs
    // really run at once and `BEGIN IMMEDIATE` is what orders them.
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("count_guard.db");
    let backend = Arc::new(
        SqliteBackend::connect(path.to_str().expect("utf-8 path"))
            .await
            .expect("connect"),
    );
    valence_testkit::run_require_count_contract(backend.clone())
        .await
        .expect("require-count contract");
    valence_testkit::run_require_count_race_contract(backend)
        .await
        .expect("race contract");
}
