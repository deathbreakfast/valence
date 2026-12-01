//! Keyset paging with `QueryCore::after`, `count_values`, ordered trait-union pages and
//! declared `indexes:` on SQLite, all under owner-scoped read privacy.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, OnceLock};

use serde_json::json;
use sqlx::Row;
use valence_backend_sqlite::SqliteBackend;
use valence_core::actor::Actor;
use valence_core::data_use::DataUsePurpose;
use valence_core::evaluator::DEFAULT_IN_MEMORY;
use valence_core::privacy_policies::common::AUTHENTICATED;
use valence_core::privacy_policies::owner::OWNER_BY_USER_FIELD;
use valence_core::query::{IntPredicate, KeysetValue, QueryCore, SortDirection};
use valence_core::schema::{SchemaMetadata, SchemaMetadataInit};
use valence_core::schema_api::{
    Schema, SchemaField, SchemaMeta, SchemaPolicies, SchemaPolicyRule, SchemaPolicyRules,
    SchemaPrivacy,
};
use valence_core::storage_layout::StorageLayout;
use valence_core::{
    DatabaseBackend, DatabaseEvaluator, IndexFunction, IndexMethod, IndexPart, RecordId,
    SchemaIndex, Valence,
};

const FILES: &str = "ks_files";
const DOCS_A: &str = "ks_docs_a";
const DOCS_B: &str = "ks_docs_b";
const INDEXED: &str = "ks_indexed";
const TABLES: [&str; 4] = [FILES, DOCS_A, DOCS_B, INDEXED];
const ROWS: i64 = 2_500;
const STATUSES: [&str; 3] = ["available", "pending_virus_scan", "quarantined"];

fn field(name: &str, field_type: &str) -> SchemaField {
    SchemaField {
        name: name.to_string(),
        field_type: field_type.to_string(),
        primary: name == "id",
        nullable: name != "id",
        indexed: false,
        unique: false,
        default: None,
        fk: None,
        validations: Vec::new(),
        policies: None,
        encrypted: false,
        personal: false,
        enum_variants: Vec::new(),
        enum_type: None,
        model_path: None,
    }
}

fn allow(name: &str, eval: &'static valence_core::privacy::PrivacyRule) -> SchemaPolicyRules {
    SchemaPolicyRules {
        allow: vec![SchemaPolicyRule {
            name: name.to_string(),
            description: None,
            evaluator: Some(eval),
        }],
        ..SchemaPolicyRules::default()
    }
}

fn indexes_for(table: &str) -> Vec<SchemaIndex> {
    if table != INDEXED {
        return Vec::new();
    }
    let part = |field: &str, function, desc| IndexPart {
        field: field.into(),
        function,
        desc,
    };
    vec![
        SchemaIndex {
            name: "my_files".into(),
            parts: vec![
                part("user", None, false),
                part("status", None, false),
                part("at", None, true),
            ],
            method: IndexMethod::BTree,
        },
        SchemaIndex {
            name: "name_ci".into(),
            parts: vec![part("name", Some(IndexFunction::Lower), false)],
            method: IndexMethod::BTree,
        },
        SchemaIndex {
            name: "name_trgm".into(),
            parts: vec![part("name", None, false)],
            method: IndexMethod::Trigram,
        },
    ]
}

/// File-like rows readable by their `user` only.
fn file_schema(table: &str) -> &'static SchemaMetadata {
    let schema: &'static Schema = Box::leak(Box::new(Schema {
        name: table.to_string(),
        version: "0.1.0".to_string(),
        databases: vec![DEFAULT_IN_MEMORY.name().to_string()],
        database_evaluator: &DEFAULT_IN_MEMORY,
        privacy: SchemaPrivacy {
            read: "test".to_string(),
            write: "test".to_string(),
        },
        policies: Some(SchemaPolicies {
            read: Some(allow("OWNER", &OWNER_BY_USER_FIELD)),
            create: Some(allow("AUTH", &AUTHENTICATED)),
            ..SchemaPolicies::default()
        }),
        fields: vec![
            field("id", "string"),
            field("user", "string"),
            field("name", "string"),
            field("size", "integer"),
            field("at", "datetime"),
            field("folder", "record<folder>"),
            field("status", "string"),
        ],
        edges: Vec::new(),
        connections: Vec::new(),
        side_effects: Vec::new(),
        iters: Vec::new(),
        composite_key: Vec::new(),
        retired_fields: Vec::new(),
        indexes: indexes_for(table),
        traits: Vec::new(),
        ttl: None,
        partition_export: None,
        ownership: None,
        meta: SchemaMeta {
            retention: "365 days".to_string(),
            row_count: 0,
            owner: "system".to_string(),
            description: None,
            repository: "https://github.com/unified-field-dev/valence".to_string(),
        },
    }));
    Box::leak(Box::new(SchemaMetadata::from_schema(schema)))
}

fn table_meta<const I: usize>() -> &'static SchemaMetadata {
    static METAS: [OnceLock<&'static SchemaMetadata>; TABLES.len()] =
        [const { OnceLock::new() }; TABLES.len()];
    METAS[I].get_or_init(|| file_schema(TABLES[I]))
}

valence_core::inventory::submit! { SchemaMetadataInit(table_meta::<0>) }
valence_core::inventory::submit! { SchemaMetadataInit(table_meta::<1>) }
valence_core::inventory::submit! { SchemaMetadataInit(table_meta::<2>) }
valence_core::inventory::submit! { SchemaMetadataInit(table_meta::<3>) }

fn purpose() -> DataUsePurpose {
    DataUsePurpose::new(
        r"**Test:** Pages and counts seeded file rows so the suite can check keyset order and per-status totals against values computed in the test. CI and developers running the suite only.",
        file!(),
        line!(),
    )
}

/// Seed row `i` with id `{prefix}{i:05}`. Every sort key repeats, so pages cross ties, and
/// bob owns every fourth row, which alice must never see or count.
fn file_row(prefix: &str, i: i64) -> serde_json::Value {
    json!({
        "id": format!("{prefix}{i:05}"),
        "user": if i % 4 == 0 { "bob" } else { "alice" },
        "name": format!("n{:03}", (i * 7) % 300),
        "size": (i * 13) % 50,
        "at": 1_700_000_000_000_i64 + ((i * 11) % 40) * 1_000,
        "folder": format!("folder:f{:02}", (i * 3) % 25),
        "status": STATUSES[(i % 3) as usize],
    })
}

async fn backend_with(tables: &[(&str, &str, std::ops::Range<i64>)]) -> Arc<dyn DatabaseBackend> {
    let backend: Arc<dyn DatabaseBackend> =
        Arc::new(SqliteBackend::connect_memory().await.expect("connect"));
    for (table, prefix, range) in tables {
        for i in range.clone() {
            backend
                .create_record(table, file_row(prefix, i))
                .await
                .unwrap();
        }
    }
    backend
}

fn alice(backend: Arc<dyn DatabaseBackend>) -> Valence {
    Valence::builder()
        .add_backend("default", backend)
        .with_actor(Actor::User {
            user_id: "alice".into(),
        })
        .build()
        .expect("build")
}

fn bare_id(row: &serde_json::Value) -> String {
    match &row["id"] {
        serde_json::Value::Object(o) => o["id"].as_str().unwrap().to_string(),
        serde_json::Value::String(s) => s.rsplit(':').next().unwrap().to_string(),
        other => panic!("unexpected id {other}"),
    }
}

/// Sort key of a seeded row, comparable in the same order the database sorts the column.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Key {
    Int(i64),
    Text(String),
}

fn key_of(row: &serde_json::Value, field: &str) -> Key {
    match &row[field] {
        serde_json::Value::Number(n) => Key::Int(n.as_i64().unwrap()),
        serde_json::Value::String(s) => Key::Text(s.clone()),
        other => panic!("unexpected {field} {other}"),
    }
}

fn cursor_value(row: &serde_json::Value, field: &str) -> KeysetValue {
    match field {
        "size" => KeysetValue::Int(row["size"].as_i64().unwrap()),
        "name" => KeysetValue::String(row["name"].as_str().unwrap().to_string()),
        "at" => KeysetValue::DateTime(
            chrono::DateTime::from_timestamp_millis(row["at"].as_i64().unwrap()).unwrap(),
        ),
        "folder" => {
            let (table, id) = row["folder"].as_str().unwrap().split_once(':').unwrap();
            KeysetValue::Record(RecordId::new(table, id))
        }
        other => panic!("no cursor for {other}"),
    }
}

/// Alice's rows of `seed` in `(field, id)` order for `direction`, as bare ids.
fn expected_order(
    seed: &[serde_json::Value],
    field: &str,
    direction: SortDirection,
) -> Vec<String> {
    let mut rows: Vec<&serde_json::Value> = seed.iter().filter(|r| r["user"] == "alice").collect();
    rows.sort_by(|a, b| {
        let ord = (key_of(a, field), bare_id(a)).cmp(&(key_of(b, field), bare_id(b)));
        match direction {
            SortDirection::Asc => ord,
            SortDirection::Desc => ord.reverse(),
        }
    });
    rows.into_iter().map(bare_id).collect()
}

/// Page `table` by `(field, id)` with keyset cursors of `page` rows until a short page.
async fn keyset_pages(
    v: &Valence,
    table: &str,
    seed: &BTreeMap<String, serde_json::Value>,
    field: &str,
    direction: SortDirection,
    page: u32,
) -> Vec<String> {
    let mut seen = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let mut q = QueryCore::new(table.to_string())
            .order_by(field.to_string(), direction)
            .order_by("id".to_string(), direction)
            .limit(page);
        if let Some(last) = &cursor {
            // The id tie-break compares bare ids, so the table part doesn't matter.
            q = q.after(
                field,
                cursor_value(&seed[last], field),
                RecordId::new("any", last.clone()),
                direction,
            );
        }
        let rows: Vec<serde_json::Value> = q.execute(v, purpose()).await.expect("page");
        let ids: Vec<String> = rows.iter().map(bare_id).collect();
        let short = ids.len() < page as usize;
        cursor = ids.last().cloned();
        seen.extend(ids);
        if short || cursor.is_none() {
            return seen;
        }
    }
}

fn seed_rows(prefix: &str, range: std::ops::Range<i64>) -> Vec<serde_json::Value> {
    range.map(|i| file_row(prefix, i)).collect()
}

fn by_id(rows: &[serde_json::Value]) -> BTreeMap<String, serde_json::Value> {
    rows.iter().map(|r| (bare_id(r), r.clone())).collect()
}

#[tokio::test]
async fn keyset_pages_every_key_type_without_gaps_or_repeats() {
    let seed = seed_rows("f", 0..ROWS);
    let v = alice(backend_with(&[(FILES, "f", 0..ROWS)]).await);
    let lookup = by_id(&seed);
    for (field, direction) in [
        ("size", SortDirection::Asc),
        ("name", SortDirection::Asc),
        ("at", SortDirection::Desc),
        ("folder", SortDirection::Asc),
        ("size", SortDirection::Desc),
    ] {
        let got = keyset_pages(&v, FILES, &lookup, field, direction, 100).await;
        let unique: HashSet<&String> = got.iter().collect();
        assert_eq!(
            unique.len(),
            got.len(),
            "{field} {direction:?}: repeated rows"
        );
        assert_eq!(
            got,
            expected_order(&seed, field, direction),
            "{field} {direction:?}: keyset order"
        );
    }
}

#[tokio::test]
async fn count_values_groups_readable_rows_by_status() {
    let seed = seed_rows("f", 0..ROWS);
    let v = alice(backend_with(&[(FILES, "f", 0..ROWS)]).await);

    let groups = QueryCore::new(FILES.into())
        .count_values(Some("status"), &v, purpose())
        .await
        .expect("count by status");
    let got: BTreeMap<String, u64> = groups
        .iter()
        .map(|g| (g.key.clone().expect("every row has a status"), g.rows))
        .collect();
    let mut want: BTreeMap<String, u64> = BTreeMap::new();
    for r in seed.iter().filter(|r| r["user"] == "alice") {
        *want
            .entry(r["status"].as_str().unwrap().to_string())
            .or_default() += 1;
    }
    assert_eq!(got, want);
    assert!(want.values().sum::<u64>() > u64::from(valence_core::MAX_QUERY_LIMIT));

    let total = QueryCore::new(FILES.into())
        .where_int("size".into(), IntPredicate::GreaterThanOrEqual(25))
        .count_values(None, &v, purpose())
        .await
        .expect("filtered count");
    let want_total = seed
        .iter()
        .filter(|r| r["user"] == "alice" && r["size"].as_i64().unwrap() >= 25)
        .count() as u64;
    assert_eq!(total.len(), 1);
    assert_eq!(total[0].key, None);
    assert_eq!(total[0].rows, want_total);

    // Bob's rows are hidden from alice's count, so an empty filter counts zero, not bob's.
    let none = QueryCore::new(FILES.into())
        .where_string(
            "user".into(),
            valence_core::query::StringPredicate::Equals("bob".into()),
        )
        .count_values(None, &v, purpose())
        .await
        .expect("bob count");
    assert_eq!(none[0].rows, 0);
}

#[tokio::test]
async fn trait_union_pages_in_order_across_tables() {
    // Each table holds more than one backend window, and the smallest sizes are inserted
    // last, so a branch that fetched unordered rows would miss them.
    let a: Vec<serde_json::Value> = (0..1_500).rev().map(|i| file_row("a", i)).collect();
    let b: Vec<serde_json::Value> = (0..1_500).rev().map(|i| file_row("b", i)).collect();
    let backend: Arc<dyn DatabaseBackend> =
        Arc::new(SqliteBackend::connect_memory().await.expect("connect"));
    for (table, rows) in [(DOCS_A, &a), (DOCS_B, &b)] {
        for row in rows {
            backend.create_record(table, row.clone()).await.unwrap();
        }
    }
    let v = alice(backend);
    let union = format!("{DOCS_A}, {DOCS_B}");
    let mut seed = a.clone();
    seed.extend(b.iter().cloned());

    let first: Vec<serde_json::Value> = QueryCore::new(union.clone())
        .order_by("size".into(), SortDirection::Asc)
        .order_by("id".into(), SortDirection::Asc)
        .limit(10)
        .execute(&v, purpose())
        .await
        .expect("first page");
    let want = expected_order(&seed, "size", SortDirection::Asc);
    assert_eq!(first.iter().map(bare_id).collect::<Vec<_>>(), want[..10]);

    let got = keyset_pages(&v, &union, &by_id(&seed), "size", SortDirection::Asc, 200).await;
    assert_eq!(got, want);
}

#[tokio::test]
async fn declared_indexes_are_created_by_typed_sync() {
    let backend = SqliteBackend::connect_memory().await.expect("connect");
    let layout = StorageLayout::from_schema(table_meta::<3>().schema).expect("layout");
    backend.sync_typed_table(&layout).await.expect("create");
    // Sync on a live table re-issues the same idempotent statements.
    backend.sync_typed_table(&layout).await.expect("resync");

    let rows = sqlx::query(
        "SELECT name, sql FROM sqlite_master WHERE type = 'index' AND tbl_name = ? ORDER BY name",
    )
    .bind(INDEXED)
    .fetch_all(backend.pool())
    .await
    .expect("indexes");
    let indexes: BTreeMap<String, String> = rows
        .iter()
        .filter_map(|r| {
            let sql: Option<String> = r.get("sql");
            sql.map(|s| (r.get::<String, _>("name"), s))
        })
        .collect();
    assert_eq!(
        indexes
            .get("valence_ix_ks_indexed_my_files")
            .map(String::as_str),
        Some(
            r#"CREATE INDEX "valence_ix_ks_indexed_my_files" ON "ks_indexed" ("user", "status", "at" DESC)"#
        )
    );
    assert_eq!(
        indexes
            .get("valence_ix_ks_indexed_name_ci")
            .map(String::as_str),
        Some(r#"CREATE INDEX "valence_ix_ks_indexed_name_ci" ON "ks_indexed" (lower("name"))"#)
    );
    assert!(
        !indexes.keys().any(|k| k.contains("name_trgm")),
        "SQLite skips trigram indexes: {indexes:?}"
    );
}
