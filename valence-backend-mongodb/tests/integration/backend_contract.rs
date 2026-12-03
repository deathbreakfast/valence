#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    clippy::print_stderr
)]
use std::sync::Arc;

use valence_backend_mongodb::MongoBackend;
use valence_testkit::{run_backend_contract, run_compare_and_merge_contract};

#[tokio::test]
async fn mongodb_backend_passes_port_contract() {
    let backend = match MongoBackend::builder().from_env_defaults().build().await {
        Ok(b) => b,
        Err(e) => {
            eprintln!("mongodb builder resolve/connect failed: {e} — skipping");
            return;
        }
    };
    let backend = Arc::new(backend) as Arc<dyn valence_core::DatabaseBackend>;
    run_backend_contract(backend)
        .await
        .expect("backend contract");
}

#[tokio::test]
async fn mongodb_backend_passes_compare_and_merge_contract() {
    let backend = match MongoBackend::builder().from_env_defaults().build().await {
        Ok(b) => b,
        Err(e) => {
            eprintln!("mongodb builder resolve/connect failed: {e} — skipping");
            return;
        }
    };
    run_compare_and_merge_contract(Arc::new(backend))
        .await
        .expect("compare_and_merge contract");
}
