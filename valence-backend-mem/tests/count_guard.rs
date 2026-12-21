//! `WriteOp::RequireCount` guards a batch, and two racing last-lead step-downs can't both pass.

use std::sync::Arc;

use valence_backend_mem::InMemoryBackend;
use valence_testkit::{run_require_count_contract, run_require_count_race_contract};

#[tokio::test]
async fn mem_require_count_contract() {
    run_require_count_contract(Arc::new(InMemoryBackend::new()))
        .await
        .expect("require-count contract");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mem_concurrent_last_lead_step_downs() {
    run_require_count_race_contract(Arc::new(InMemoryBackend::new()))
        .await
        .expect("race contract");
}
