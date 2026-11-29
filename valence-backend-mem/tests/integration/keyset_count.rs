//! Keyset paging with `QueryCore::after` and `count_values` on the in-memory backend, which
//! filters rows by the compiled SQL text.

#![allow(clippy::expect_used)]

use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::json;
use valence_backend_mem::InMemoryBackend;
use valence_core::data_use::DataUsePurpose;
use valence_core::query::{KeysetValue, QueryCore, SortDirection};
use valence_core::{DatabaseBackend, RecordId, Valence};

const TABLE: &str = "mem_keyset_file";
const ROWS: i64 = 1_200;

fn purpose() -> DataUsePurpose {
    DataUsePurpose::new(
        r"**Test:** Pages and counts seeded rows so the suite can check keyset order and group totals against values computed in the test. CI and developers running the suite only.",
        file!(),
        line!(),
    )
}

fn row(i: i64) -> serde_json::Value {
    json!({
        "id": format!("r{i:05}"),
        "name": format!("n{:03}", (i * 7) % 300),
        "size": (i * 13) % 50,
        "folder": format!("folder:f{:02}", (i * 3) % 25),
        "status": if i % 2 == 0 { "available" } else { "quarantined" },
    })
}

fn bare_id(row: &serde_json::Value) -> String {
    match &row["id"] {
        serde_json::Value::Object(o) => o["id"].as_str().expect("id").to_string(),
        serde_json::Value::String(s) => s.rsplit(':').next().expect("id").to_string(),
        other => panic!("unexpected id {other}"),
    }
}

fn cursor(row: &serde_json::Value, field: &str) -> KeysetValue {
    match field {
        "size" => KeysetValue::Int(row["size"].as_i64().expect("size")),
        "name" => KeysetValue::String(row["name"].as_str().expect("name").to_string()),
        _ => {
            let (table, id) = row["folder"]
                .as_str()
                .expect("folder")
                .split_once(':')
                .expect(":");
            KeysetValue::Record(RecordId::new(table, id))
        }
    }
}

async fn valence() -> Valence {
    let backend = Arc::new(InMemoryBackend::new());
    for i in 0..ROWS {
        backend.create_record(TABLE, row(i)).await.expect("create");
    }
    Valence::builder()
        .add_backend("default", backend)
        .build()
        .expect("build")
}

#[tokio::test]
async fn keyset_pages_match_sorted_order() {
    let v = valence().await;
    let seed: BTreeMap<String, serde_json::Value> =
        (0..ROWS).map(|i| (format!("r{i:05}"), row(i))).collect();
    for (field, direction) in [
        ("size", SortDirection::Asc),
        ("name", SortDirection::Desc),
        ("folder", SortDirection::Asc),
    ] {
        let mut want: Vec<&serde_json::Value> = seed.values().collect();
        want.sort_by(|a, b| {
            let key = |r: &serde_json::Value| (r[field].to_string(), bare_id(r));
            let ord = if field == "size" {
                (a["size"].as_i64(), bare_id(a)).cmp(&(b["size"].as_i64(), bare_id(b)))
            } else {
                key(a).cmp(&key(b))
            };
            match direction {
                SortDirection::Asc => ord,
                SortDirection::Desc => ord.reverse(),
            }
        });
        let want: Vec<String> = want.into_iter().map(bare_id).collect();

        let mut got = Vec::new();
        let mut last: Option<String> = None;
        loop {
            let mut q = QueryCore::new(TABLE.into())
                .order_by(field.into(), direction)
                .order_by("id".into(), direction)
                .limit(150);
            if let Some(id) = &last {
                q = q.after(
                    field,
                    cursor(&seed[id], field),
                    RecordId::new(TABLE, id.clone()),
                    direction,
                );
            }
            let rows: Vec<serde_json::Value> = q.execute(&v, purpose()).await.expect("page");
            let ids: Vec<String> = rows.iter().map(bare_id).collect();
            let done = ids.len() < 150;
            last = ids.last().cloned();
            got.extend(ids);
            if done {
                break;
            }
        }
        assert_eq!(got, want, "{field} {direction:?}");
    }
}

#[tokio::test]
async fn count_values_groups_past_one_window() {
    let v = valence().await;
    let mut groups = QueryCore::new(TABLE.into())
        .count_values(Some("status"), &v, purpose())
        .await
        .expect("count");
    groups.sort_by(|a, b| a.key.cmp(&b.key));
    let got: Vec<(Option<&str>, u64)> = groups.iter().map(|g| (g.key.as_deref(), g.rows)).collect();
    assert_eq!(
        got,
        vec![(Some("available"), 600), (Some("quarantined"), 600)]
    );

    let empty = QueryCore::new("mem_keyset_missing".into())
        .count_values(None, &v, purpose())
        .await
        .expect("empty count");
    assert_eq!((empty.len(), empty[0].rows), (1, 0));
}
