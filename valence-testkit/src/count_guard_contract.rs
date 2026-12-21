//! Shared contract for `WriteOp::RequireCount` on backends whose `apply_batch` is atomic.

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use valence_core::backend::{DatabaseBackend, WriteOp};
use valence_core::{Error, Result};

/// Table name no earlier run has created.
fn fresh_table(prefix: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    format!("{prefix}_{nanos}")
}

/// Guard: at least `at_least` rows of `table` hold the lead seat on `team`.
fn leads_at_least(table: &str, team: &str, at_least: u64) -> WriteOp {
    WriteOp::RequireCount {
        table: table.to_string(),
        filter: vec![("team".into(), json!(team)), ("seat".into(), json!("lead"))],
        at_least,
    }
}

fn assert_precondition_failed(result: Result<Vec<Value>>, why: &str) {
    match result {
        Err(Error::PreconditionFailed(_)) => {}
        other => panic!("{why}: expected PreconditionFailed, got {other:?}"),
    }
}

/// Check that a count guard lets a batch commit only while enough rows match.
///
/// Covers a passing guard (returns `null`, the batch's writes land), a failing guard
/// (`PreconditionFailed`, nothing written), a guard that sees the batch's earlier writes,
/// `null` matching an unset field, and a table that doesn't exist counting zero. Uses fresh
/// table names, so shared databases can be reused across runs.
///
/// # Errors
///
/// Returns the backend error from setup or from a batch expected to succeed; assertion
/// failures panic.
pub async fn run_require_count_contract(backend: Arc<dyn DatabaseBackend>) -> Result<()> {
    let backend = backend.as_ref();
    let table = fresh_table("count_guard");
    for row in [
        json!({"id": "m1", "team": "t1", "seat": "lead", "note": ""}),
        json!({"id": "m2", "team": "t1", "seat": "lead", "note": ""}),
        json!({"id": "m3", "team": "t1", "seat": "member", "note": ""}),
        json!({"id": "m4", "team": "t2", "seat": "lead", "note": ""}),
        json!({"id": "m5", "team": "t3", "note": ""}),
    ] {
        backend.create_record(&table, row).await?;
    }

    // Two leads on t1: a guard of 2 passes and the write lands.
    let rows = backend
        .apply_batch(vec![
            leads_at_least(&table, "t1", 2),
            WriteOp::Merge {
                table: table.clone(),
                id: "m3".into(),
                patch: json!({"note": "guarded"}),
            },
        ])
        .await?;
    assert_eq!(rows[0], Value::Null, "a guard returns null");
    let m3 = backend.get_record(&table, "m3").await?.expect("m3");
    assert_eq!(m3["note"], "guarded");

    // A guard of 3 fails and the delete behind it never happens. The error names only the
    // threshold: the count ignores read privacy, so the number of matching rows stays out.
    let result = backend
        .apply_batch(vec![
            leads_at_least(&table, "t1", 3),
            WriteOp::Delete {
                table: table.clone(),
                id: "m1".into(),
            },
        ])
        .await;
    if let Err(Error::PreconditionFailed(message)) = &result {
        assert_eq!(message, &format!("{table}: fewer than 3 matching rows"));
    }
    assert_precondition_failed(result, "only two leads on t1");
    assert!(backend.get_record(&table, "m1").await?.is_some());

    // A guard after a write counts the batch's own change; the failure rolls it back.
    assert_precondition_failed(
        backend
            .apply_batch(vec![
                WriteOp::Delete {
                    table: table.clone(),
                    id: "m1".into(),
                },
                leads_at_least(&table, "t1", 2),
            ])
            .await,
        "the batch's own delete leaves one lead",
    );
    assert!(
        backend.get_record(&table, "m1").await?.is_some(),
        "a failed guard rolls back writes queued before it"
    );

    // `null` matches a row that never set the field.
    let unset_seat = |at_least| WriteOp::RequireCount {
        table: table.clone(),
        filter: vec![("team".into(), json!("t3")), ("seat".into(), Value::Null)],
        at_least,
    };
    backend.apply_batch(vec![unset_seat(1)]).await?;
    assert_precondition_failed(
        backend.apply_batch(vec![unset_seat(2)]).await,
        "one row on t3 has no seat",
    );

    // A table nobody has written counts zero.
    let missing = fresh_table("count_guard_missing");
    let count_missing = |at_least| WriteOp::RequireCount {
        table: missing.clone(),
        filter: Vec::new(),
        at_least,
    };
    backend.apply_batch(vec![count_missing(0)]).await?;
    assert_precondition_failed(
        backend.apply_batch(vec![count_missing(1)]).await,
        "a missing table has no rows",
    );
    Ok(())
}

/// Two leads step down at the same moment, each guarded by "at least two leads": exactly
/// one batch commits and the team keeps one lead.
///
/// Runs the race twice, once with each lead deleting their own row and once with each
/// demoting themselves to `member`. The two batches run on separate tasks, so backends
/// with a connection pool really do run them at once.
///
/// # Errors
///
/// Returns the backend error from setup, or any error other than
/// [`Error::PreconditionFailed`] from either batch; assertion failures panic.
pub async fn run_require_count_race_contract(backend: Arc<dyn DatabaseBackend>) -> Result<()> {
    for demote in [false, true] {
        let table = fresh_table(if demote {
            "lead_race_demote"
        } else {
            "lead_race_leave"
        });
        for id in ["a", "b"] {
            backend
                .create_record(&table, json!({"id": id, "team": "t", "seat": "lead"}))
                .await?;
        }
        let step_down = |id: &'static str| {
            let backend = Arc::clone(&backend);
            let table = table.clone();
            let write = if demote {
                WriteOp::Merge {
                    table: table.clone(),
                    id: id.into(),
                    patch: json!({"seat": "member"}),
                }
            } else {
                WriteOp::Delete {
                    table: table.clone(),
                    id: id.into(),
                }
            };
            tokio::spawn(async move {
                backend
                    .apply_batch(vec![leads_at_least(&table, "t", 2), write])
                    .await
            })
        };
        let (a, b) = (step_down("a"), step_down("b"));
        let results = [
            a.await.map_err(|e| Error::Internal(e.to_string()))?,
            b.await.map_err(|e| Error::Internal(e.to_string()))?,
        ];
        let mut committed = 0;
        for result in results {
            match result {
                Ok(_) => committed += 1,
                Err(Error::PreconditionFailed(_)) => {}
                Err(e) => return Err(e),
            }
        }
        assert_eq!(
            committed, 1,
            "exactly one step-down commits (demote: {demote})"
        );
        let mut leads = 0;
        for id in ["a", "b"] {
            if let Some(row) = backend.get_record(&table, id).await? {
                if row["seat"] == "lead" {
                    leads += 1;
                }
            }
        }
        assert_eq!(leads, 1, "the team keeps one lead (demote: {demote})");
    }
    Ok(())
}
