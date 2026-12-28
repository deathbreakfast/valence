use crate::query::predicates::{IntPredicate, SortDirection, StringPredicate};
use crate::query::QueryCore;

#[test]
fn simple_string_equals_emits_parameterized_where() {
    let query = QueryCore::new("widget".to_string())
        .where_string(
            "name".to_string(),
            StringPredicate::Equals("alpha".to_string()),
        )
        .limit(10);
    let (sql, params) = query.to_surrealql().expect("compile");
    assert!(sql.contains("SELECT * FROM widget"));
    assert!(sql.contains("name = $param_0"));
    assert!(sql.contains("LIMIT 10"));
    assert_eq!(params.len(), 1);
    assert_eq!(params[0].1, serde_json::json!("alpha"));
}

#[test]
fn string_not_equals_and_in_emit_parameterized_where() {
    let (sql, params) = QueryCore::new("widget".to_string())
        .where_string("name".to_string(), StringPredicate::NotEquals("a".into()))
        .where_string(
            "kind".to_string(),
            StringPredicate::In(vec!["x".into(), "y".into()]),
        )
        .to_surrealql()
        .expect("compile");
    assert!(sql.contains("name != $param_0"), "got {sql}");
    assert!(sql.contains("kind IN $param_1"), "got {sql}");
    assert_eq!(params[1].1, serde_json::json!(["x", "y"]));
}

#[test]
fn string_in_empty_list_matches_nothing() {
    let (sql, params) = QueryCore::new("widget".to_string())
        .where_string("kind".to_string(), StringPredicate::In(vec![]))
        .to_surrealql()
        .expect("compile");
    assert!(sql.contains("false"), "got {sql}");
    assert_eq!(params, Vec::<(String, serde_json::Value)>::new());
}

#[test]
fn string_not_equals_and_in_emit_document_sql() {
    let (sql, params) = QueryCore::new("widget".to_string())
        .where_string("name".to_string(), StringPredicate::NotEquals("a".into()))
        .where_string(
            "kind".to_string(),
            StringPredicate::In(vec!["x".into(), "y".into()]),
        )
        .to_sql()
        .expect("compile");
    assert!(
        sql.contains("(name IS NULL OR name != $param_0)"),
        "got {sql}"
    );
    assert!(
        sql.contains("(kind = $param_1 OR kind = $param_2)"),
        "got {sql}"
    );
    assert_eq!(params.len(), 3);
}

#[test]
fn string_in_empty_list_document_sql_matches_nothing() {
    let (sql, params) = QueryCore::new("widget".to_string())
        .where_string("kind".to_string(), StringPredicate::In(vec![]))
        .to_sql()
        .expect("compile");
    assert!(sql.contains("1 = 0"), "got {sql}");
    assert_eq!(params, Vec::<(String, serde_json::Value)>::new());
}

#[test]
fn string_in_on_id_binds_bare_ids() {
    let (sql, params) = QueryCore::new("widget".to_string())
        .where_string(
            "id".to_string(),
            StringPredicate::In(vec!["widget:a".into(), "b".into()]),
        )
        .to_sql()
        .expect("compile");
    assert!(
        sql.contains("(id = $param_0 OR id = $param_1)"),
        "got {sql}"
    );
    assert_eq!(params[0].1, serde_json::json!("a"));
    assert_eq!(params[1].1, serde_json::json!("b"));
}

#[test]
fn int_range_and_order_by() {
    let query = QueryCore::new("scoreboard".to_string())
        .where_int("score".to_string(), IntPredicate::GreaterThanOrEqual(10))
        .where_int("score".to_string(), IntPredicate::LessThan(100))
        .order_by("score".to_string(), SortDirection::Desc)
        .limit(5);
    let (sql, params) = query.to_surrealql().expect("compile");
    assert!(sql.contains("score >= $param_0"));
    assert!(sql.contains("score < $param_1"));
    assert!(sql.contains("ORDER BY score DESC"));
    assert!(sql.contains("LIMIT 5"));
    assert_eq!(params.len(), 2);
}

#[test]
fn projection_and_offset() {
    let query = QueryCore::new("item".to_string())
        .select(vec!["id".to_string(), "name".to_string()])
        .offset(20);
    let (sql, _) = query.to_surrealql().expect("compile");
    assert!(sql.contains("SELECT id, name FROM item"));
    assert!(sql.contains("START 20"));
}

#[test]
fn search_fields_or_contains_clause() {
    let query = QueryCore::new("article".to_string())
        .set_search_fields(vec!["title".to_string(), "body".to_string()])
        .search("rust".to_string());
    let (sql, params) = query.to_surrealql().expect("compile");
    assert!(sql.contains("title CONTAINS $param_0"));
    assert!(sql.contains("body CONTAINS $param_1"));
    assert!(sql.contains(" OR "));
    assert_eq!(params[0].1, serde_json::json!("rust"));
    assert_eq!(params[1].1, serde_json::json!("rust"));
}

#[test]
fn id_equals_uses_record_binding() {
    let query = QueryCore::new("project".to_string()).where_string(
        "id".to_string(),
        StringPredicate::Equals("project:abc".to_string()),
    );
    let (sql, params) = query.to_surrealql().expect("compile");
    assert!(sql.contains("type::record("));
    assert_eq!(params.len(), 2);
}

#[test]
fn starts_with_emits_surreal_string_fn_not_like() {
    let query = QueryCore::new("project".to_string())
        .where_string(
            "name".to_string(),
            StringPredicate::StartsWith("cx-".to_string()),
        )
        .order_by("name".to_string(), SortDirection::Desc)
        .limit(25)
        .offset(10);
    let (sql, params) = query.to_surrealql().expect("compile");
    assert!(
        sql.contains("string::starts_with(name, $param_0)"),
        "got {sql}"
    );
    assert!(!sql.to_uppercase().contains(" LIKE "));
    assert!(sql.contains("ORDER BY name DESC"));
    assert!(sql.contains("LIMIT 25"));
    assert!(sql.contains("START 10"));
    assert_eq!(params[0].1, serde_json::json!("cx-"));
}

#[test]
fn string_less_than_emits_lt_and_limit() {
    let query = QueryCore::new("catalog_ttl_probe".to_string())
        .select(vec!["id".to_string()])
        .where_string(
            crate::ttl::EXPIRE_AT_FIELD.to_string(),
            StringPredicate::LessThan("2020-01-01T00:00:00+00:00".to_string()),
        )
        .order_by(crate::ttl::EXPIRE_AT_FIELD.to_string(), SortDirection::Asc)
        .limit(32);
    let (sql, params) = query.to_surrealql().expect("compile");
    assert!(
        sql.contains(&format!("{} < $param_0", crate::ttl::EXPIRE_AT_FIELD)),
        "got {sql}"
    );
    assert!(sql.contains("LIMIT 32"), "got {sql}");
    assert_eq!(params[0].1, serde_json::json!("2020-01-01T00:00:00+00:00"));
}

fn sub_named(table: &str, name: &str) -> QueryCore {
    QueryCore::new(table.to_string()).where_string(
        "name".to_string(),
        StringPredicate::Equals(name.to_string()),
    )
}

/// Every param key is unique and each value is bound to the key the text references.
fn assert_distinct_bindings(sql: &str, params: &[(String, serde_json::Value)], values: &[&str]) {
    let keys: std::collections::HashSet<_> = params.iter().map(|(k, _)| k.as_str()).collect();
    assert_eq!(keys.len(), params.len(), "duplicate param keys: {params:?}");
    for v in values {
        let (key, _) = params
            .iter()
            .find(|(_, p)| p == &serde_json::json!(v))
            .unwrap_or_else(|| panic!("value {v} missing from {params:?}"));
        assert!(sql.contains(&format!("${key}")), "{key} not in {sql}");
    }
}

#[test]
fn two_connection_exists_clauses_keep_distinct_params() {
    let query = QueryCore::new("task".to_string())
        .where_connection_exists("a".into(), "x".into(), sub_named("x", "one"))
        .where_connection_exists("b".into(), "y".into(), sub_named("y", "two"));
    let (sql, params) = query.to_surrealql().expect("surreal");
    assert_distinct_bindings(&sql, &params, &["one", "two"]);
    let (sql, params) = query.to_sql().expect("sql");
    assert_distinct_bindings(&sql, &params, &["one", "two"]);
}

#[test]
fn two_connection_exists_reverse_clauses_keep_distinct_params() {
    let query = QueryCore::new("task".to_string())
        .where_connection_exists_reverse("x".into(), "a".into(), sub_named("x", "one"))
        .where_connection_exists_reverse("y".into(), "b".into(), sub_named("y", "two"));
    let (sql, params) = query.to_surrealql().expect("surreal");
    assert_distinct_bindings(&sql, &params, &["one", "two"]);
    let (sql, params) = query.to_sql().expect("sql");
    assert_distinct_bindings(&sql, &params, &["one", "two"]);
}

#[test]
fn two_many_to_many_exists_clauses_keep_distinct_params() {
    use crate::schema::{SchemaMetadata, SchemaRegistry};
    use crate::schema_api::{Schema, SchemaConnection, SchemaMeta, SchemaPrivacy};
    let schema = Box::leak(Box::new(Schema {
        name: "m2m_param_probe".to_string(),
        version: "1.0.0".to_string(),
        databases: vec!["default".to_string()],
        database_evaluator: &crate::DEFAULT_IN_MEMORY,
        privacy: SchemaPrivacy {
            read: "public".to_string(),
            write: "service".to_string(),
        },
        policies: None,
        fields: Vec::new(),
        edges: Vec::new(),
        connections: vec![SchemaConnection {
            name: "peers".to_string(),
            from_table: "m2m_param_probe".to_string(),
            from_field: "id".to_string(),
            to_table: "m2m_param_probe".to_string(),
            cardinality: "ManyToMany".to_string(),
            required: false,
            on_delete: "Cascade".to_string(),
            label: "peers".to_string(),
            model_path: None,
            reverse_field: None,
            edge_table: Some("m2m_param_probe_edge".to_string()),
            edge_policy: None,
            target_trait: None,
        }],
        side_effects: Vec::new(),
        iters: Vec::new(),
        composite_key: Vec::new(),
        traits: Vec::new(),
        retired_fields: Vec::new(),
        indexes: Vec::new(),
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
    SchemaRegistry::register_overlay(Box::leak(Box::new(SchemaMetadata::from_schema(schema))));

    let query = QueryCore::new("task".to_string())
        .where_connection_exists_many_to_many(
            "m2m_param_probe_edge".into(),
            "tag".into(),
            sub_named("tag", "one"),
        )
        .where_connection_exists_many_to_many(
            "m2m_param_probe_edge".into(),
            "tag".into(),
            sub_named("tag", "two"),
        );
    let (sql, params) = query.to_surrealql().expect("surreal");
    assert_distinct_bindings(&sql, &params, &["one", "two"]);
    let (sql, params) = query.to_sql().expect("sql");
    assert_distinct_bindings(&sql, &params, &["one", "two"]);
}

#[test]
fn record_in_ors_one_record_match_per_id() {
    use crate::query::RecordPredicate;
    use crate::RecordId;
    let query = QueryCore::new("dispute".to_string()).where_record(
        "topic".to_string(),
        RecordPredicate::In(vec![
            RecordId::new("topic", "a"),
            RecordId::new("topic", "b"),
        ]),
    );
    let (sql, params) = query.to_surrealql().expect("compile");
    assert!(
        sql.contains("topic = type::record($param_0_tb, $param_0_id)"),
        "{sql}"
    );
    assert!(
        sql.contains("topic = type::record($param_1_tb, $param_1_id)"),
        "{sql}"
    );
    assert!(sql.contains(") OR ("), "{sql}");
    assert_eq!(params.len(), 6);
}

#[test]
fn record_in_with_no_ids_emits_false() {
    use crate::query::RecordPredicate;
    let query = QueryCore::new("dispute".to_string())
        .where_record("topic".to_string(), RecordPredicate::In(Vec::new()));
    let (sql, params) = query.to_surrealql().expect("compile");
    assert!(sql.contains("WHERE false"), "{sql}");
    assert_eq!(params, Vec::<(String, serde_json::Value)>::new());
}
