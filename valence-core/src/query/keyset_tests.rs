//! Keyset predicates, `where_any` and `after`: compiled SQL, and the document-row filter
//! running that SQL over rows.

use super::*;
use crate::compiled_query::CompiledQuery;
use crate::RecordId;

fn filter(query: &QueryCore, rows: &[serde_json::Value]) -> Vec<String> {
    let (sql, params) = query.to_sql().expect("compile");
    let compiled = CompiledQuery::new(sql, params);
    apply_equality_where(rows.to_vec(), &compiled)
        .into_iter()
        .map(|r| r["name"].as_str().unwrap().to_string())
        .collect()
}

fn rows() -> Vec<serde_json::Value> {
    vec![
        serde_json::json!({"id": {"table": "file", "id": "a"}, "name": "n1", "size": 10, "owner": "user:u1", "at": 1000}),
        serde_json::json!({"id": {"table": "file", "id": "b"}, "name": "n2", "size": 20, "owner": "user:u2", "at": 2000}),
        serde_json::json!({"id": {"table": "file", "id": "c"}, "name": "n3", "size": 20, "owner": "user:u2", "at": 2000}),
        serde_json::json!({"id": {"table": "file", "id": "d"}, "name": "n4", "size": 30, "owner": "user:u3", "at": 3000}),
    ]
}

#[test]
fn string_ordering_predicates_compile_to_comparisons() {
    let q = QueryCore::new("file".into())
        .where_string("name".into(), StringPredicate::GreaterThan("n1".into()))
        .where_string("name".into(), StringPredicate::LessThanOrEqual("n3".into()));
    let (sql, params) = q.to_sql().unwrap();
    assert!(sql.contains("name > $param_0"), "{sql}");
    assert!(sql.contains("name <= $param_1"), "{sql}");
    assert_eq!(params[0].1, serde_json::json!("n1"));
    assert_eq!(filter(&q, &rows()), vec!["n2", "n3"]);

    let q = QueryCore::new("file".into()).where_string(
        "name".into(),
        StringPredicate::GreaterThanOrEqual("n3".into()),
    );
    assert_eq!(filter(&q, &rows()), vec!["n3", "n4"]);
}

#[test]
fn id_ordering_uses_the_bare_id() {
    let q = QueryCore::new("file".into()).where_record(
        "id".into(),
        RecordPredicate::GreaterThan(RecordId::new("file", "b")),
    );
    let (sql, params) = q.to_sql().unwrap();
    assert!(sql.contains("id > $param_0"), "{sql}");
    assert_eq!(params[0].1, serde_json::json!("b"));
    assert_eq!(filter(&q, &rows()), vec!["n3", "n4"]);

    let q = QueryCore::new("file".into())
        .where_string("id".into(), StringPredicate::LessThan("file:c".into()));
    assert_eq!(filter(&q, &rows()), vec!["n1", "n2"]);
}

#[test]
fn record_ordering_compares_table_qualified_ids() {
    let q = QueryCore::new("file".into()).where_record(
        "owner".into(),
        RecordPredicate::LessThan(RecordId::new("user", "u3")),
    );
    let (sql, params) = q.to_sql().unwrap();
    assert!(sql.contains("owner < $param_0"), "{sql}");
    assert_eq!(params[0].1, serde_json::json!("user:u3"));
    assert_eq!(filter(&q, &rows()), vec!["n1", "n2", "n3"]);
}

#[test]
fn where_any_is_one_term_anded_with_other_filters() {
    let q = QueryCore::new("file".into())
        .where_int("size".into(), IntPredicate::GreaterThan(10))
        .where_any(vec![
            vec![WhereClause::String(
                "name".into(),
                StringPredicate::Equals("n2".into()),
            )],
            vec![
                WhereClause::Int("size".into(), IntPredicate::Equals(30)),
                WhereClause::String("name".into(), StringPredicate::Equals("n4".into())),
            ],
        ]);
    let (sql, _) = q.to_sql().unwrap();
    assert!(
        sql.contains(
            "size > $param_0 AND (name = $param_1 OR (size = $param_2 AND name = $param_3))"
        ),
        "{sql}"
    );
    assert_eq!(filter(&q, &rows()), vec!["n2", "n4"]);
}

#[test]
fn where_any_with_no_groups_matches_nothing() {
    let q = QueryCore::new("file".into()).where_any(Vec::new());
    assert_eq!(filter(&q, &rows()), Vec::<String>::new());
}

#[test]
fn where_any_rejects_empty_groups_and_connection_filters() {
    let q = QueryCore::new("file".into()).where_any(vec![Vec::new()]);
    assert!(matches!(q.to_sql(), Err(crate::Error::Validation(_))));

    let q = QueryCore::new("file".into()).where_any(vec![vec![
        WhereClause::ConnectionContainsManyToMany {
            edge_table: "file_tags".into(),
            target: RecordId::new("tag", "t1"),
        },
    ]]);
    assert!(matches!(q.to_sql(), Err(crate::Error::Validation(_))));
}

#[test]
fn after_pages_past_ties_for_each_key_type() {
    let last = RecordId::new("file", "b");
    let cases = [
        ("size", KeysetValue::Int(20)),
        (
            "at",
            KeysetValue::DateTime(chrono::DateTime::from_timestamp_millis(2000).unwrap()),
        ),
        ("owner", KeysetValue::Record(RecordId::new("user", "u2"))),
    ];
    for (field, value) in cases {
        let q = QueryCore::new("file".into()).after(field, value, last.clone(), SortDirection::Asc);
        assert_eq!(filter(&q, &rows()), vec!["n3", "n4"], "{field}");
    }
    let q = QueryCore::new("file".into()).after(
        "name",
        KeysetValue::String("n2".into()),
        last,
        SortDirection::Asc,
    );
    assert_eq!(filter(&q, &rows()), vec!["n3", "n4"]);
}

#[test]
fn after_descending_pages_backwards() {
    let q = QueryCore::new("file".into()).after(
        "size",
        KeysetValue::Int(20),
        RecordId::new("file", "c"),
        SortDirection::Desc,
    );
    let (sql, _) = q.to_sql().unwrap();
    assert!(
        sql.contains("(size < $param_0 OR (size = $param_1 AND id < $param_2))"),
        "{sql}"
    );
    assert_eq!(filter(&q, &rows()), vec!["n1", "n2"]);
}

#[cfg(feature = "compiler-surreal")]
#[test]
fn surreal_keyset_compiles_record_comparisons() {
    let q = QueryCore::new("file".into()).after(
        "name",
        KeysetValue::String("n2".into()),
        RecordId::new("file", "b"),
        SortDirection::Asc,
    );
    let (sql, _) = q.to_surrealql().unwrap();
    assert!(sql.contains("name > $param_0"), "{sql}");
    assert!(sql.contains("id > type::record($param_"), "{sql}");
}

#[test]
fn text_ordering_keeps_colons_in_plain_values() {
    let rows = vec![
        serde_json::json!({"id": "file:a", "name": "a:z"}),
        serde_json::json!({"id": "file:b", "name": "b"}),
    ];
    let q = QueryCore::new("file".into())
        .where_string("name".into(), StringPredicate::LessThan("a~".into()));
    assert_eq!(filter(&q, &rows), vec!["a:z"]);

    // `table:id` string ids compare by their bare id.
    let q = QueryCore::new("file".into()).where_record(
        "id".into(),
        RecordPredicate::GreaterThan(RecordId::new("file", "a")),
    );
    assert_eq!(filter(&q, &rows), vec!["b"]);
}
