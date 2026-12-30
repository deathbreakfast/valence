//! The generated `<connection>_target_ids_for` reads the ManyToMany targets of many rows in
//! one call and returns one list per row, in the order the rows were given.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;

use codegen_host::{Label, Note};
use valence::{Actor, DatabaseBackend, Error, InMemoryBackend, Model, RecordId, Valence};

fn alice() -> Valence {
    let backend = Arc::new(InMemoryBackend::new());
    Valence::builder()
        .add_backend("default", backend as Arc<dyn DatabaseBackend>)
        .with_actor(Actor::System {
            operation: "many_to_many_target_ids_for_lab".into(),
        })
        .build()
        .expect("build")
        .with_actor(Actor::User {
            user_id: "alice".into(),
        })
}

async fn note(v: &Valence, title: &str) -> Note {
    Note::create(
        Note::new("alice".into(), title.into()).expect("new note"),
        v,
        valence::use_!(r"In the **batched label read** suite, we **create one of alice's notes** so later steps can label it and read its labels. Developers running that example suite use this row."),
    )
    .await
    .expect("create note")
}

async fn label(v: &Valence, name: &str) -> Label {
    Label::create(
        Label::new(name.into()).expect("new label"),
        v,
        valence::use_!(r"In the **batched label read** suite, we **create a label** so later steps can attach it to notes. Developers running that example suite use this row."),
    )
    .await
    .expect("create label")
}

async fn relate(v: &Valence, n: &Note, l: &Label) {
    n.relate_to_label(
        l,
        v,
        valence::use_!(r"In the **batched label read** suite, we **attach a label to a note** so the batched read has edges to return. Developers running that example suite use this edge."),
    )
    .await
    .expect("relate");
}

fn sorted(ids: &[RecordId]) -> Vec<String> {
    let mut out: Vec<String> = ids.iter().map(ToString::to_string).collect();
    out.sort();
    out
}

#[tokio::test]
async fn target_ids_for_returns_one_list_per_row_in_order_happy() {
    let v = alice();
    let (n1, n2, n3) = (
        note(&v, "one").await,
        note(&v, "two").await,
        note(&v, "three").await,
    );
    let (errands, home) = (label(&v, "errands").await, label(&v, "home").await);
    relate(&v, &n1, &errands).await;
    relate(&v, &n1, &home).await;
    relate(&v, &n2, &home).await;

    let got = Note::labels_target_ids_for(
        &[n2.clone(), n3.clone(), n1.clone()],
        &v,
        valence::use_!(r"In the **batched label read** suite, we **read the labels of several notes at once** so the suite can check each note gets its own list. Developers running that example suite use these ids."),
    )
    .await
    .expect("batched read");

    let id = |l: &Label| l.id().expect("label id").to_string();
    assert_eq!(got.len(), 3);
    assert_eq!(sorted(&got[0]), vec![id(&home)]);
    assert!(
        got[1].is_empty(),
        "a note with no labels gets an empty list"
    );
    let mut both = vec![id(&errands), id(&home)];
    both.sort();
    assert_eq!(sorted(&got[2]), both);

    for (row, targets) in [&n2, &n3, &n1].into_iter().zip(&got) {
        let one_by_one = row
            .get_labels(
                &v,
                valence::use_!(r"In the **batched label read** suite, we **read one note's labels** so the suite can compare it with the batched read. Developers running that example suite use these labels."),
            )
            .await
            .expect("single read");
        let ids: Vec<RecordId> = one_by_one.iter().filter_map(|l| l.id().cloned()).collect();
        assert_eq!(sorted(targets), sorted(&ids));
    }
}

#[tokio::test]
async fn target_ids_for_empty_rows_returns_nothing_happy() {
    let v = alice();
    let got = Note::labels_target_ids_for(
        &[],
        &v,
        valence::use_!(r"In the **batched label read** suite, we **read labels for no notes** so the suite can check an empty page reads nothing. Developers running that example suite use this result."),
    )
    .await
    .expect("empty read");
    assert_eq!(got.len(), 0, "no rows, no lists");
}

#[tokio::test]
async fn target_ids_for_row_without_id_is_rejected_sad() {
    let v = alice();
    let unsaved = Note::new("alice".into(), "draft".into()).expect("new note");
    let err = Note::labels_target_ids_for(
        &[unsaved],
        &v,
        valence::use_!(r"In the **batched label read** suite, we **try to read labels of an unsaved note** so the suite can check rows without an id are refused. Developers running that example suite see this error."),
    )
    .await
    .expect_err("unsaved row");
    assert!(matches!(err, Error::Validation(_)), "got {err:?}");
}
