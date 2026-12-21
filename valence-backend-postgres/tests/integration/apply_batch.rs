//! Same `apply_batch` contract as SQLite.
//!
//! Skips when `DATABASE_URL` is unset (local CI without Postgres).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::print_stderr)]
use std::sync::Arc;

use valence_backend_postgres::PostgresBackend;
use valence_testkit::run_apply_batch_contract;

#[tokio::test]
async fn postgres_apply_batch_contract() {
    let backend = match PostgresBackend::builder().from_env_defaults().build().await {
        Ok(b) => b,
        Err(e) => {
            eprintln!("postgres builder resolve/connect failed: {e} — skipping");
            return;
        }
    };
    run_apply_batch_contract(Arc::new(backend))
        .await
        .expect("apply_batch contract");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_count_guard_and_concurrent_step_downs() {
    let backend = match PostgresBackend::builder().from_env_defaults().build().await {
        Ok(b) => Arc::new(b),
        Err(e) => {
            eprintln!("postgres builder resolve/connect failed: {e} — skipping");
            return;
        }
    };
    valence_testkit::run_require_count_contract(backend.clone())
        .await
        .expect("require-count contract");
    valence_testkit::run_require_count_race_contract(backend)
        .await
        .expect("race contract");
}
