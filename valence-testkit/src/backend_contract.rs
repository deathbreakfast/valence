//! Shared [`DatabaseBackend`] port contract for adapter adapters.

use std::sync::Arc;

use valence_core::actor::Actor;
use valence_core::backend::DatabaseBackend;
use valence_core::compiled_query::CompiledQuery;
use valence_core::data_use::DataUsePurpose;
use valence_core::query::{NullPredicate, QueryCore, RecordPredicate, StringPredicate};
use valence_core::record_id::RecordId;
use valence_core::Result;
use valence_core::Valence;

const CONTRACT_TABLE: &str = "valence_backend_contract";

/// Minimal port contract every storage adapter should satisfy before matrix E2E.
pub async fn run_backend_contract(backend: Arc<dyn DatabaseBackend>) -> Result<()> {
    get_missing_record_returns_none(backend.as_ref()).await?;
    create_get_roundtrip(backend.as_ref()).await?;
    update_merge_upsert(backend.as_ref()).await?;
    delete_idempotent(backend.as_ref()).await?;
    compiled_query_select(backend.as_ref()).await?;
    relate_unrelate_edges(backend.as_ref()).await?;
    edge_targets_many(backend.as_ref()).await?;
    define_unique_index_idempotent(backend.as_ref()).await?;
    duplicate_unique_index_rejected(backend.as_ref()).await?;
    ensure_schemaless_table_lazy(backend.as_ref()).await?;
    Ok(())
}

async fn get_missing_record_returns_none(backend: &dyn DatabaseBackend) -> Result<()> {
    backend.ensure_schemaless_table(CONTRACT_TABLE).await?;
    assert!(
        backend
            .get_record(CONTRACT_TABLE, "missing_contract_id")
            .await?
            .is_none(),
        "missing record should return None"
    );
    Ok(())
}

async fn create_get_roundtrip(backend: &dyn DatabaseBackend) -> Result<()> {
    let created = backend
        .create_record(
            CONTRACT_TABLE,
            serde_json::json!({"id": "c1", "name": "alpha"}),
        )
        .await?;
    assert_eq!(created.get("name").and_then(|v| v.as_str()), Some("alpha"));

    let fetched = backend
        .get_record(CONTRACT_TABLE, "c1")
        .await?
        .expect("record exists");
    assert_eq!(fetched.get("name").and_then(|v| v.as_str()), Some("alpha"));
    Ok(())
}

async fn update_merge_upsert(backend: &dyn DatabaseBackend) -> Result<()> {
    let caps = backend.capabilities();
    backend
        .update_record(
            CONTRACT_TABLE,
            "c1",
            serde_json::json!({"id": "c1", "name": "beta", "score": 1}),
        )
        .await?;

    if caps.supports_merge {
        let merged = backend
            .merge_record(CONTRACT_TABLE, "c1", serde_json::json!({"score": 2}))
            .await?;
        assert_eq!(merged.get("score").and_then(|v| v.as_i64()), Some(2));
        // A merge must return the COMPLETE row, not just the patched keys — fields
        // never named in the patch (here, "name") must still be present and
        // untouched. This is the invariant valence-backend-hybrid's write-through
        // mirror cache depends on: it trusts merge_record's return value as
        // authoritative and caches it whole.
        assert_eq!(
            merged.get("name").and_then(|v| v.as_str()),
            Some("beta"),
            "merge_record must return unpatched fields unchanged, not drop them"
        );
    }

    let upserted = backend
        .upsert_record(
            CONTRACT_TABLE,
            "c2",
            serde_json::json!({"id": "c2", "name": "gamma"}),
        )
        .await?;
    assert_eq!(upserted.get("name").and_then(|v| v.as_str()), Some("gamma"));
    Ok(())
}

async fn delete_idempotent(backend: &dyn DatabaseBackend) -> Result<()> {
    backend.delete_record(CONTRACT_TABLE, "c1").await?;
    assert!(backend.get_record(CONTRACT_TABLE, "c1").await?.is_none());
    backend.delete_record(CONTRACT_TABLE, "c1").await?;
    Ok(())
}

async fn compiled_query_select(backend: &dyn DatabaseBackend) -> Result<()> {
    // Seed an INTEGER-shaped datetime so SELECT * maps prove numeric JSON (not
    // stringified unix timestamps — the SQLite map_select_row regression).
    let _ = backend
        .create_record(
            CONTRACT_TABLE,
            serde_json::json!({
                "id": "cq1",
                "name": "select-probe",
                "at": 1_700_000_000_i64
            }),
        )
        .await?;
    let compiled = CompiledQuery::new(format!("SELECT * FROM {CONTRACT_TABLE} LIMIT 10"), vec![]);
    let rows = backend.execute_compiled_query(&compiled).await?;
    assert!(
        !rows.is_empty(),
        "compiled SELECT * should return seeded rows"
    );
    let row = rows
        .iter()
        .find(|r| {
            r.get("id").and_then(|v| v.as_str()) == Some("cq1")
                || r.get("id")
                    .and_then(|v| v.get("id"))
                    .and_then(|v| v.as_str())
                    == Some("cq1")
        })
        .or_else(|| rows.first())
        .expect("row");
    if let Some(at) = row.get("at") {
        assert!(
            at.is_i64() || at.as_u64().is_some(),
            "datetime unix timestamp must be JSON number, got {at:?}"
        );
        assert_eq!(
            at.as_i64().or_else(|| at.as_u64().map(|u| u as i64)),
            Some(1_700_000_000)
        );
    }
    Ok(())
}

async fn relate_unrelate_edges(backend: &dyn DatabaseBackend) -> Result<()> {
    if !backend.capabilities().supports_graph_edges {
        return Ok(());
    }

    let _ = backend
        .create_record(
            CONTRACT_TABLE,
            serde_json::json!({"id": "n1", "name": "left"}),
        )
        .await?;
    let _ = backend
        .create_record(
            CONTRACT_TABLE,
            serde_json::json!({"id": "n2", "name": "right"}),
        )
        .await?;

    let from = RecordId::new(CONTRACT_TABLE, "n1");
    let to = RecordId::new(CONTRACT_TABLE, "n2");
    backend.relate_edge(&from, "contract_edge", &to).await?;
    let targets = backend.get_edge_targets(&from, "contract_edge").await?;
    assert_ne!(targets, Vec::<RecordId>::new());
    backend.unrelate_edge(&from, "contract_edge", &to).await?;
    Ok(())
}

/// `get_edge_targets_many` answers per source, in order, and agrees with the single read:
/// a duplicate source, a source with no edges, an unknown source, a second source table
/// and more sources than one SQL chunk.
async fn edge_targets_many(backend: &dyn DatabaseBackend) -> Result<()> {
    if !backend.capabilities().supports_graph_edges {
        return Ok(());
    }
    const EDGE: &str = "contract_edge_many";
    const OTHER_TABLE: &str = "valence_backend_contract_other";
    let node = |id: &str| RecordId::new(CONTRACT_TABLE, id);
    for id in ["m1", "m2", "t1", "t2"] {
        let _ = backend
            .create_record(CONTRACT_TABLE, serde_json::json!({"id": id, "name": id}))
            .await?;
    }
    let _ = backend
        .create_record(
            OTHER_TABLE,
            serde_json::json!({"id": "m1", "name": "other"}),
        )
        .await?;
    backend.relate_edge(&node("m1"), EDGE, &node("t1")).await?;
    backend.relate_edge(&node("m1"), EDGE, &node("t2")).await?;
    backend
        .relate_edge(&RecordId::new(OTHER_TABLE, "m1"), EDGE, &node("t2"))
        .await?;

    let mut from = vec![
        node("m2"),
        node("m1"),
        RecordId::new(OTHER_TABLE, "m1"),
        node("missing"),
        node("m1"),
    ];
    // Push past one chunk so the SQL backends split the IN list.
    from.extend((0..520).map(|i| node(&format!("absent{i}"))));
    from.push(node("m1"));

    let got = backend.get_edge_targets_many(&from, EDGE).await?;
    assert_eq!(got.len(), from.len(), "one list per source");
    for (source, targets) in from.iter().zip(&got) {
        let mut want = backend.get_edge_targets(source, EDGE).await?;
        let mut have = targets.clone();
        want.sort_by_key(ToString::to_string);
        have.sort_by_key(ToString::to_string);
        assert_eq!(have, want, "targets of {source}");
    }
    assert_eq!(got[1].len(), 2, "m1 has two targets");
    assert_eq!(
        got[2],
        vec![node("t2")],
        "the other table's m1 is its own source"
    );
    assert!(
        got[0].is_empty() && got[3].is_empty(),
        "no edges, no targets"
    );
    assert_eq!(backend.get_edge_targets_many(&[], EDGE).await?.len(), 0);

    backend
        .unrelate_edge(&node("m1"), EDGE, &node("t1"))
        .await?;
    backend
        .unrelate_edge(&node("m1"), EDGE, &node("t2"))
        .await?;
    backend
        .unrelate_edge(&RecordId::new(OTHER_TABLE, "m1"), EDGE, &node("t2"))
        .await?;
    Ok(())
}

async fn define_unique_index_idempotent(backend: &dyn DatabaseBackend) -> Result<()> {
    match backend.define_unique_index(CONTRACT_TABLE, "name").await {
        Ok(()) => {
            backend.define_unique_index(CONTRACT_TABLE, "name").await?;
        }
        Err(e) if e.to_string().contains("not supported") => {}
        Err(e) => return Err(e),
    }
    Ok(())
}

async fn duplicate_unique_index_rejected(backend: &dyn DatabaseBackend) -> Result<()> {
    if backend
        .define_unique_index("contract_unique_sad", "email")
        .await
        .is_err()
    {
        return Ok(());
    }

    backend
        .ensure_schemaless_table("contract_unique_sad")
        .await?;
    backend
        .create_record(
            "contract_unique_sad",
            serde_json::json!({"id": "u1", "email": "dup@example.com"}),
        )
        .await?;
    let duplicate = backend
        .create_record(
            "contract_unique_sad",
            serde_json::json!({"id": "u2", "email": "dup@example.com"}),
        )
        .await;
    assert!(
        duplicate.is_err(),
        "duplicate unique index value should be rejected"
    );
    Ok(())
}

async fn ensure_schemaless_table_lazy(backend: &dyn DatabaseBackend) -> Result<()> {
    backend
        .ensure_schemaless_table("lazy_contract_table")
        .await?;
    let _ = backend
        .create_record("lazy_contract_table", serde_json::json!({"id": "lazy1"}))
        .await?;
    Ok(())
}

const FILTER_TABLE: &str = "valence_backend_contract_filters";

/// Every backend that runs this (mem, sqlite, surreal, postgres) must pick the same rows for
/// string and null filters.
///
/// Covers `Contains` / `StartsWith` / `EndsWith` (with and without `%`, `_` and `\` in the
/// needle) and record `IS NONE` / `IS SOME`, so a mem-backed test sees what sqlite would.
/// Rows that never wrote the record field, rows that wrote it as null and rows that set it
/// must split into `IS NONE` (absent and null) and `IS SOME` (set) with nothing in both.
/// Also covers record `In` (on a field and on the primary key, including an empty id list)
/// and a record predicate combined with a string predicate, where both must hold.
/// Needs a registered query compiler, so it stays out of [`run_backend_contract`], which stub
/// backends also run.
pub async fn run_row_filter_parity(backend: Arc<dyn DatabaseBackend>) -> Result<()> {
    backend.ensure_schemaless_table(FILTER_TABLE).await?;
    let rows = [
        ("f1", "core", Some("owner:o1")),
        ("f2", "Hardcore", None),
        ("f3", "100%", Some("owner:o2")),
        ("f4", "100x", None),
        ("f5", "a_b", None),
        ("f6", "axb", None),
        ("f7", "a\\b", None),
    ];
    // `f8` writes `owner` as an explicit null; `f2` and friends never write it.
    for (id, name, owner) in rows {
        let mut doc = serde_json::json!({"id": id, "name": name});
        // A record link in its typed-column shape (`table:id`), for the `In` and combined cases.
        if let Some(team) = match id {
            "f1" | "f2" => Some("team:t1"),
            "f3" => Some("team:t2"),
            _ => None,
        } {
            doc["team"] = serde_json::json!(team);
        }
        if let Some(o) = owner {
            let (table, rid) = o.split_once(':').expect("table:id");
            doc["owner"] = serde_json::json!({"table": table, "id": rid});
        }
        backend.create_record(FILTER_TABLE, doc).await?;
    }
    backend
        .create_record(
            FILTER_TABLE,
            serde_json::json!({"id": "f8", "name": "nulled", "owner": null}),
        )
        .await?;
    let valence = Valence::builder()
        .add_backend("default", backend)
        .with_actor(Actor::User {
            user_id: "alice".into(),
        })
        .build()?;

    let ids = |q: QueryCore| {
        let valence = valence.clone();
        async move {
            let purpose = DataUsePurpose::new(
                r"**Test:** Filters fixture rows by string and null predicates so the backend contract can check every adapter returns the same rows. CI and developers running the suite only.",
                file!(),
                line!(),
            );
            let found: Vec<serde_json::Value> = q.execute(&valence, purpose).await?;
            let mut ids: Vec<String> = found
                .iter()
                .filter_map(|r| r["id"].as_str().or_else(|| r["id"]["id"].as_str()))
                .map(|id| id.rsplit(':').next().unwrap_or(id).to_string())
                .collect();
            ids.sort();
            Ok::<_, valence_core::Error>(ids)
        }
    };
    let string = |pred| QueryCore::new(FILTER_TABLE.to_string()).where_string("name".into(), pred);
    let expect = |got: Vec<String>, want: &[&str], what: &str| {
        assert_eq!(got, want, "{what}");
    };

    expect(
        ids(string(StringPredicate::Contains("core".into()))).await?,
        &["f1", "f2"],
        "contains",
    );
    expect(
        ids(string(StringPredicate::StartsWith("core".into()))).await?,
        &["f1"],
        "starts_with",
    );
    expect(
        ids(string(StringPredicate::EndsWith("core".into()))).await?,
        &["f1", "f2"],
        "ends_with",
    );
    expect(
        ids(string(StringPredicate::Contains("%".into()))).await?,
        &["f3"],
        "contains %",
    );
    expect(
        ids(string(StringPredicate::StartsWith("100%".into()))).await?,
        &["f3"],
        "starts_with 100%",
    );
    expect(
        ids(string(StringPredicate::Contains("a_b".into()))).await?,
        &["f5"],
        "contains _",
    );
    expect(
        ids(string(StringPredicate::EndsWith("\\b".into()))).await?,
        &["f7"],
        "ends_with backslash",
    );
    // `NotEquals` keeps rows where the field is absent; `team` is only written on f1..f3.
    let team_text =
        |pred| QueryCore::new(FILTER_TABLE.to_string()).where_string("team".into(), pred);
    expect(
        ids(team_text(StringPredicate::NotEquals("team:t1".into()))).await?,
        &["f3", "f4", "f5", "f6", "f7", "f8"],
        "team not_equals t1 (absent rows match)",
    );
    expect(
        ids(string(StringPredicate::NotEquals("core".into()))).await?,
        &["f2", "f3", "f4", "f5", "f6", "f7", "f8"],
        "name not_equals core",
    );
    expect(
        ids(string(StringPredicate::In(vec![
            "core".into(),
            "100%".into(),
            "nope".into(),
        ])))
        .await?,
        &["f1", "f3"],
        "name in {core, 100%, nope}",
    );
    expect(
        ids(string(StringPredicate::In(vec!["a\\b".into()]))).await?,
        &["f7"],
        "name in {a\\b}",
    );
    expect(
        ids(string(StringPredicate::In(vec![]))).await?,
        &[],
        "name in {}",
    );
    expect(
        ids(team_text(StringPredicate::In(vec!["team:t2".into()]))).await?,
        &["f3"],
        "team in {t2} skips absent rows",
    );
    let id_text = |pred| QueryCore::new(FILTER_TABLE.to_string()).where_string("id".into(), pred);
    expect(
        ids(id_text(StringPredicate::In(vec![
            "f2".into(),
            "f5".into(),
            "f99".into(),
        ])))
        .await?,
        &["f2", "f5"],
        "id string in {f2, f5, f99}",
    );
    expect(
        ids(id_text(StringPredicate::NotEquals("f1".into()))).await?,
        &["f2", "f3", "f4", "f5", "f6", "f7", "f8"],
        "id not_equals f1",
    );
    expect(
        ids(
            string(StringPredicate::NotEquals("core".into())).where_record(
                "team".into(),
                RecordPredicate::In(vec![RecordId::new("team", "t1")]),
            ),
        )
        .await?,
        &["f2"],
        "name not_equals core and team t1",
    );

    let owner = |pred| QueryCore::new(FILTER_TABLE.to_string()).where_null("owner".into(), pred);
    let none = ids(owner(NullPredicate::IsNone)).await?;
    expect(
        none.clone(),
        &["f2", "f4", "f5", "f6", "f7", "f8"],
        "owner is none (absent or null)",
    );
    let some = ids(owner(NullPredicate::IsSome)).await?;
    expect(some.clone(), &["f1", "f3"], "owner is some");
    assert!(
        none.iter().all(|id| !some.contains(id)) && none.len() + some.len() == rows.len() + 1,
        "is_none and is_some must partition the rows"
    );

    let teams = |ids: &[&str]| {
        let rids = ids.iter().map(|id| RecordId::new("team", *id)).collect();
        QueryCore::new(FILTER_TABLE.to_string())
            .where_record("team".into(), RecordPredicate::In(rids))
    };
    expect(
        ids(teams(&["t1", "t2", "t9"])).await?,
        &["f1", "f2", "f3"],
        "team in {t1, t2, t9}",
    );
    expect(ids(teams(&["t2"])).await?, &["f3"], "team in {t2}");
    expect(ids(teams(&[])).await?, &[], "team in {}");
    let by_id = |ids: &[&str]| {
        let rids = ids
            .iter()
            .map(|id| RecordId::new(FILTER_TABLE, *id))
            .collect();
        QueryCore::new(FILTER_TABLE.to_string()).where_id_in(rids)
    };
    expect(
        ids(by_id(&["f2", "f5", "f99"])).await?,
        &["f2", "f5"],
        "id in {f2, f5, f99}",
    );
    expect(ids(by_id(&[])).await?, &[], "id in {}");

    let team_and_name = |team: &str, pred| {
        QueryCore::new(FILTER_TABLE.to_string())
            .where_record(
                "team".into(),
                RecordPredicate::Equals(RecordId::new("team", team)),
            )
            .where_string("name".into(), pred)
    };
    expect(
        ids(team_and_name("t1", StringPredicate::Equals("core".into()))).await?,
        &["f1"],
        "team t1 and name core",
    );
    expect(
        ids(team_and_name("t2", StringPredicate::Equals("core".into()))).await?,
        &[],
        "team t2 and name core",
    );
    expect(
        ids(team_and_name(
            "t1",
            StringPredicate::Contains("core".into()),
        ))
        .await?,
        &["f1", "f2"],
        "team t1 and name contains core",
    );
    expect(
        ids(team_and_name(
            "t1",
            StringPredicate::StartsWith("Hard".into()),
        ))
        .await?,
        &["f2"],
        "team t1 and name starts with Hard",
    );
    Ok(())
}
