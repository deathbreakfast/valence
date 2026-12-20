//! `ModelBatch::require_at_least` (a count guard checked inside the batch) with
//! `ModelBatch::delete_now` and `batch_update`: the last-lead guard, made atomic.
//!
//! Notes stand in for team seats: alice's notes titled `lead` are her lead seats.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;

use codegen_host::{Label, Note};
use serde_json::json;
use tokio::sync::Barrier;
use valence::{
    Actor, BatchCreatable, DatabaseBackend, Error, InMemoryBackend, Model, ModelBatch, RecordId,
    Valence,
};

struct Lab {
    backend: Arc<dyn DatabaseBackend>,
    alice: Valence,
    bob: Valence,
}

fn lab() -> Lab {
    let backend: Arc<dyn DatabaseBackend> = Arc::new(InMemoryBackend::new());
    let valence = Valence::builder()
        .add_backend("default", Arc::clone(&backend))
        .with_actor(Actor::System {
            operation: "model_batch_guarded_delete_lab".into(),
        })
        .build()
        .expect("build");
    let alice = valence.with_actor(Actor::User {
        user_id: "alice".into(),
    });
    let bob = valence.with_actor(Actor::User {
        user_id: "bob".into(),
    });
    Lab {
        backend,
        alice,
        bob,
    }
}

fn note(id: &str, user: &str, title: &str) -> Note {
    let mut n = Note::new(user.into(), title.into()).expect("new");
    n.set_id(RecordId::new("note", id));
    n
}

async fn seed(viewer: &Valence, id: &str, title: &str) {
    Note::upsert(
        id,
        note(id, "alice", title),
        viewer,
        valence::use_!(r"In the **guarded batch delete** suite, we **save a note by id** so later steps have a seat to step down from. Developers running that example suite use this row."),
    )
    .await
    .expect("seed note");
}

/// Guard: alice still holds at least `n` lead seats.
fn require_leads(batch: &mut ModelBatch<'_>, n: u64) {
    batch.require_at_least::<Note, _, _>([("user", json!("alice")), ("title", json!("lead"))], n);
}

async fn queue_delete(batch: &mut ModelBatch<'_>, id: &str) -> valence::Result<()> {
    batch
        .delete_now::<Note>(
            id,
            valence::use_!(r"In the **guarded batch delete** suite, we **queue a note delete in a batch** so the suite can check guarded, privacy-checked deletes. Developers running that example suite use this row."),
        )
        .await
}

async fn queue_demote(batch: &mut ModelBatch<'_>, id: &str) -> valence::Result<()> {
    Note::batch_update(
        id,
        note(id, "alice", "member"),
        batch,
        valence::use_!(r"In the **guarded batch delete** suite, we **queue a note retitle in a batch** so the suite can check a guarded demotion. Developers running that example suite use this row."),
    )
    .await
}

async fn stored(lab: &Lab, id: &str) -> Option<serde_json::Value> {
    lab.backend.get_record("note", id).await.expect("raw read")
}

#[tokio::test]
async fn guarded_delete_commits_only_while_another_lead_remains() {
    let lab = lab();
    seed(&lab.alice, "n1", "lead").await;
    seed(&lab.alice, "n2", "lead").await;

    let mut batch = ModelBatch::new(&lab.alice);
    require_leads(&mut batch, 2);
    queue_delete(&mut batch, "n1").await.expect("queue delete");
    batch.commit().await.expect("two leads before the delete");
    assert!(stored(&lab, "n1").await.is_none());

    let mut batch = ModelBatch::new(&lab.alice);
    require_leads(&mut batch, 2);
    queue_delete(&mut batch, "n2").await.expect("queue delete");
    let err = batch.commit().await.expect_err("n2 is the last lead");
    assert!(matches!(err, Error::PreconditionFailed(_)), "{err:?}");
    assert!(stored(&lab, "n2").await.is_some(), "the last lead stays");
}

#[tokio::test]
async fn batch_delete_checks_delete_privacy_when_queued_sad() {
    let lab = lab();
    seed(&lab.alice, "n1", "lead").await;

    let mut batch = ModelBatch::new(&lab.bob);
    let err = queue_delete(&mut batch, "n1")
        .await
        .expect_err("only alice may delete n1");
    assert!(matches!(err, Error::Privacy(_)), "{err:?}");
    let err = queue_delete(&mut batch, "nope")
        .await
        .expect_err("no such row");
    assert!(matches!(err, Error::NotFound(_)), "{err:?}");
    assert!(batch.is_empty());
    assert!(stored(&lab, "n1").await.is_some());
}

#[tokio::test]
async fn batch_delete_unlinks_edges_only_after_commit() {
    let lab = lab();
    seed(&lab.alice, "n1", "lead").await;
    let n1 = Note::get(
        "n1",
        &lab.alice,
        valence::use_!(r"In the **guarded batch delete** suite, we **load a note** so the suite can label it before deleting it. Developers running that example suite use this row."),
    )
    .await
    .expect("get")
    .expect("n1");
    let label = Label::create(
        Label::new("errands".into()).expect("new label"),
        &lab.alice,
        valence::use_!(r"In the **guarded batch delete** suite, we **create a label** so the suite can check a batched delete unlinks it. Developers running that example suite use this row."),
    )
    .await
    .expect("create label");
    n1.relate_to_label(
        &label,
        &lab.alice,
        valence::use_!(r"In the **guarded batch delete** suite, we **attach a label to the note** so the suite can check a batched delete unlinks it. Developers running that example suite use this edge."),
    )
    .await
    .expect("relate");
    let endpoint = RecordId::new("note", "n1");
    let edges = || async {
        lab.backend
            .get_edge_targets(&endpoint, "note_label")
            .await
            .expect("edges")
            .len()
    };
    assert_eq!(edges().await, 1);

    // Deleting the label is what unlinks `note_label` edges: the graph removes edges when
    // the connection's target goes. A failed guard deletes nothing and unlinks nothing.
    let label_id = label.id().expect("label id").id().to_string();
    let mut batch = ModelBatch::new(&lab.alice);
    require_leads(&mut batch, 2);
    batch
        .delete_now::<Label>(
            &label_id,
            valence::use_!(r"In the **guarded batch delete** suite, we **queue a label delete in a batch** so the suite can check its edges go only once the batch commits. Developers running that example suite use this row."),
        )
        .await
        .expect("queue label delete");
    let err = batch.commit().await.expect_err("n1 is the only lead");
    assert!(matches!(err, Error::PreconditionFailed(_)), "{err:?}");
    assert!(lab
        .backend
        .get_record("label", &label_id)
        .await
        .expect("raw")
        .is_some());
    assert_eq!(edges().await, 1, "edges stay when the batch fails");

    let mut batch = ModelBatch::new(&lab.alice);
    batch
        .delete_now::<Label>(
            &label_id,
            valence::use_!(r"In the **guarded batch delete** suite, we **queue a label delete in a batch** so the suite can check its edges go only once the batch commits. Developers running that example suite use this row."),
        )
        .await
        .expect("queue label delete");
    batch.commit().await.expect("unguarded delete");
    assert!(lab
        .backend
        .get_record("label", &label_id)
        .await
        .expect("raw")
        .is_none());
    assert_eq!(edges().await, 0, "edges are unlinked after commit");
}

/// Two step-downs race: both queue (passing their privacy checks) before either commits.
async fn race(lab: &Lab, demote: bool) {
    seed(&lab.alice, "a", "lead").await;
    seed(&lab.alice, "b", "lead").await;
    let barrier = Arc::new(Barrier::new(2));
    let step_down = |id: &'static str| {
        let alice = lab.alice.clone();
        let barrier = Arc::clone(&barrier);
        tokio::spawn(async move {
            let mut batch = ModelBatch::new(&alice);
            require_leads(&mut batch, 2);
            if demote {
                queue_demote(&mut batch, id).await?;
            } else {
                queue_delete(&mut batch, id).await?;
            }
            barrier.wait().await;
            batch.commit().await.map(|_| ())
        })
    };
    let (a, b) = (step_down("a"), step_down("b"));
    let results = [a.await.expect("join a"), b.await.expect("join b")];
    let committed = results.iter().filter(|r| r.is_ok()).count();
    assert_eq!(committed, 1, "exactly one step-down commits: {results:?}");
    assert!(
        results
            .iter()
            .any(|r| matches!(r, Err(Error::PreconditionFailed(_)))),
        "the other sees the guard fail: {results:?}"
    );
    let mut leads = 0;
    for id in ["a", "b"] {
        if stored(lab, id)
            .await
            .is_some_and(|row| row["title"] == "lead")
        {
            leads += 1;
        }
    }
    assert_eq!(leads, 1, "alice keeps one lead seat");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_last_lead_deletes_only_one_commits() {
    race(&lab(), false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_last_lead_demotions_only_one_commits() {
    race(&lab(), true).await;
}
