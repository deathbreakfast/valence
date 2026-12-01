//! `sum_values` / `count_values` pushed down to SQL on SQLite return exactly what the
//! row-loading path returns: owner-scoped rows, rows hidden by block rules, rows pending
//! deletion (including the first row of a group), a field-private group column, and Read
//! rules with no row filter.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::{Arc, OnceLock};

use serde_json::json;
use valence_backend_sqlite::SqliteBackend;
use valence_core::actor::Actor;
use valence_core::data_use::DataUsePurpose;
use valence_core::evaluator::DEFAULT_IN_MEMORY;
use valence_core::privacy::PrivacyRule;
use valence_core::privacy_policies::common::{AUTHENTICATED, PUBLIC_READ, SYSTEM_ONLY};
use valence_core::privacy_policies::owner::OWNER_BY_USER_FIELD;
use valence_core::query::{AggregatePath, QueryCore, StringPredicate, SumGroup};
use valence_core::schema::{SchemaMetadata, SchemaMetadataInit};
use valence_core::schema_api::{
    Schema, SchemaField, SchemaMeta, SchemaPolicies, SchemaPolicyRule, SchemaPolicyRules,
    SchemaPrivacy,
};
use valence_core::{
    CurrencyCode, DatabaseBackend, DatabaseEvaluator, Error, OwnershipService, Valence,
};

const TABLES: [&str; 5] = [
    "pd_lines",
    "pd_buckets",
    "pd_custom",
    "pd_record",
    "pd_mixed",
];

/// A rule Valence can't restate as SQL, so aggregates over it load rows.
static PUBLIC_FLAG: PrivacyRule = PrivacyRule {
    name: "public_flag",
    description: None,
    check: |record, _| record.get("memo").and_then(|m| m.as_str()) != Some("secret"),
};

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

fn rules(rules: &[&'static PrivacyRule]) -> Vec<SchemaPolicyRule> {
    rules
        .iter()
        .map(|&eval| SchemaPolicyRule {
            name: eval.name.to_string(),
            description: None,
            evaluator: Some(eval),
        })
        .collect()
}

fn read_policy(table: &str) -> SchemaPolicyRules {
    match table {
        // Owners always read their rows; other signed-in actors are blocked; anyone else
        // (anonymous) falls through to the public allow.
        "pd_buckets" => SchemaPolicyRules {
            always_allow: rules(&[&OWNER_BY_USER_FIELD]),
            block: rules(&[&AUTHENTICATED]),
            allow: rules(&[&PUBLIC_READ]),
            ..SchemaPolicyRules::default()
        },
        "pd_custom" => SchemaPolicyRules {
            allow: rules(&[&OWNER_BY_USER_FIELD, &PUBLIC_FLAG]),
            ..SchemaPolicyRules::default()
        },
        _ => SchemaPolicyRules {
            allow: rules(&[&OWNER_BY_USER_FIELD]),
            ..SchemaPolicyRules::default()
        },
    }
}

/// Ledger lines: `user` owns the row (a `record<user>` on `pd_record`), `tier` is readable
/// by System only.
fn line_schema(table: &str) -> &'static SchemaMetadata {
    let mut tier = field("tier", "string");
    tier.policies = Some(SchemaPolicies {
        read: Some(SchemaPolicyRules {
            allow: rules(&[&SYSTEM_ONLY]),
            ..SchemaPolicyRules::default()
        }),
        ..SchemaPolicies::default()
    });
    let user_type = if table == "pd_record" {
        "record<user>"
    } else {
        "string"
    };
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
            read: Some(read_policy(table)),
            create: Some(SchemaPolicyRules {
                allow: rules(&[&AUTHENTICATED]),
                ..SchemaPolicyRules::default()
            }),
            ..SchemaPolicies::default()
        }),
        fields: vec![
            field("id", "string"),
            field("user", user_type),
            field("account", "string"),
            tier,
            field("units", "integer"),
            field("amount", "currency"),
            field("memo", "string"),
        ],
        edges: Vec::new(),
        connections: Vec::new(),
        side_effects: Vec::new(),
        iters: Vec::new(),
        composite_key: Vec::new(),
        indexes: Vec::new(),
        retired_fields: Vec::new(),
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
    METAS[I].get_or_init(|| line_schema(TABLES[I]))
}

valence_core::inventory::submit! { SchemaMetadataInit(table_meta::<0>) }
valence_core::inventory::submit! { SchemaMetadataInit(table_meta::<1>) }
valence_core::inventory::submit! { SchemaMetadataInit(table_meta::<2>) }
valence_core::inventory::submit! { SchemaMetadataInit(table_meta::<3>) }
valence_core::inventory::submit! { SchemaMetadataInit(table_meta::<4>) }

fn purpose() -> DataUsePurpose {
    DataUsePurpose::new(
        r"**Test:** Sums and counts seeded ledger lines so the suite can check that SQL and row-by-row aggregation agree. CI and developers running the suite only.",
        file!(),
        line!(),
    )
}

const ROWS: i64 = 2500;

/// Rows pending deletion: `l00001` and `l00003` are the first alice rows of accounts a1
/// and a0, so pushdown has to find the next row to keep group order.
const PENDING: [i64; 6] = [1, 3, 5, 6, 1000, 2001];

fn line_id(i: i64) -> String {
    format!("l{i:05}")
}

/// Bob owns every fourth line below `ROWS`; the rest are alice's. Alice's extra line
/// `ROWS` has no amounts.
fn line(i: i64, table: &str) -> serde_json::Value {
    let owner = if i % 4 == 0 && i != ROWS {
        "bob"
    } else {
        "alice"
    };
    let user = if table == "pd_record" {
        json!({"table": "user", "id": owner})
    } else {
        json!(owner)
    };
    if i == ROWS {
        return json!({"id": line_id(i), "user": user, "account": "a1", "tier": "t0", "memo": "x"});
    }
    json!({
        "id": line_id(i),
        "user": user,
        "account": format!("a{}", i % 3),
        "tier": format!("t{}", i % 2),
        "units": i,
        "amount": {"code": "USD", "amount_minor": i * 10},
        "memo": if i % 10 == 7 { "secret" } else { "x" },
    })
}

async fn seed(table: &str, rows: Vec<serde_json::Value>, pending: &[i64]) -> Valence {
    let backend: Arc<dyn DatabaseBackend> =
        Arc::new(SqliteBackend::connect_memory().await.expect("connect"));
    for row in rows {
        backend.create_record(table, row).await.unwrap();
    }
    let v = Valence::builder()
        .add_backend("default", backend)
        .with_actor(alice())
        .build()
        .expect("build");
    for &i in pending {
        OwnershipService::mark_pending_deletion(table, &line_id(i), &v)
            .await
            .expect("mark pending");
    }
    v
}

async fn seed_lines(table: &str) -> Valence {
    seed(
        table,
        (0..=ROWS).map(|i| line(i, table)).collect(),
        &PENDING,
    )
    .await
}

fn alice() -> Actor {
    Actor::User {
        user_id: "alice".into(),
    }
}

fn actors() -> [Actor; 4] {
    [
        alice(),
        Actor::User {
            user_id: "bob".into(),
        },
        Actor::System {
            operation: "aggregate_test".into(),
        },
        Actor::Anonymous,
    ]
}

/// Run one aggregate both ways, check they agree and that SQL ran when `pushed`.
async fn both(
    query: &QueryCore,
    field: Option<&str>,
    group_by: Option<&str>,
    v: &Valence,
    pushed: bool,
) -> Vec<SumGroup> {
    let (auto, path) = query
        .clone()
        .aggregate_values(field, group_by, None, v, purpose())
        .await
        .unwrap();
    let (rows, _) = query
        .clone()
        .aggregate_values(field, group_by, Some(AggregatePath::Rows), v, purpose())
        .await
        .unwrap();
    let expected = if pushed {
        AggregatePath::Sql
    } else {
        AggregatePath::Rows
    };
    assert_eq!(
        path,
        expected,
        "{field:?} by {group_by:?} as {:?}",
        v.actor()
    );
    assert_eq!(auto, rows, "{field:?} by {group_by:?} as {:?}", v.actor());
    auto
}

/// Every sum and count shape, for every actor, on `table`.
async fn assert_paths_agree(table: &str, v: &Valence, pushed: bool) {
    let query = QueryCore::new(table.into());
    for actor in actors() {
        let v = v.with_actor(actor);
        for field in [None, Some("units"), Some("amount")] {
            for group_by in [None, Some("account"), Some("user")] {
                both(&query, field, group_by, &v, pushed).await;
            }
            // `tier` is hidden from everyone but System, so it can't group in SQL.
            both(&query, field, Some("tier"), &v, false).await;
        }
        let filtered = query
            .clone()
            .where_string("account".into(), StringPredicate::Equals("a1".into()));
        both(&filtered, Some("units"), Some("account"), &v, pushed).await;
    }
}

fn readable_lines() -> impl Iterator<Item = i64> + Clone {
    (0..ROWS).filter(|i| i % 4 != 0 && !PENDING.contains(i))
}

#[tokio::test]
async fn owner_scoped_totals_match_rows_and_skip_pending_deletions() {
    let v = seed_lines("pd_lines").await;
    assert_paths_agree("pd_lines", &v, true).await;

    let by_account = QueryCore::new("pd_lines".into())
        .sum_values("units", Some("account"), &v, purpose())
        .await
        .unwrap();
    // a2's first readable line is l00002, a1's is l00007 (l00001 pending, l00004 bob's)
    // and a0's is l00009 (l00000 bob's, l00003 and l00006 pending): groups come back in
    // that order.
    let keys: Vec<_> = by_account.iter().map(|g| g.key.clone().unwrap()).collect();
    assert_eq!(keys, ["a2", "a1", "a0"]);
    for group in &by_account {
        let account: i64 = group.key.as_deref().unwrap()[1..].parse().unwrap();
        let lines = readable_lines().filter(|i| i % 3 == account);
        assert_eq!(group.sum, lines.clone().sum::<i64>(), "a{account}");
        assert_eq!(group.rows, lines.count() as u64, "a{account}");
    }

    let counts = QueryCore::new("pd_lines".into())
        .count_values(None, &v, purpose())
        .await
        .unwrap();
    // The extra line has no amounts but still counts.
    assert_eq!(counts[0].rows, readable_lines().count() as u64 + 1);

    let usd = QueryCore::new("pd_lines".into())
        .sum_values("amount", None, &v, purpose())
        .await
        .unwrap();
    assert_eq!(usd[0].currency, Some(CurrencyCode::Usd));
    assert_eq!(usd[0].sum, readable_lines().map(|i| i * 10).sum::<i64>());

    let anon = v.with_actor(Actor::Anonymous);
    let nothing = QueryCore::new("pd_lines".into())
        .count_values(Some("account"), &anon, purpose())
        .await
        .unwrap();
    assert_eq!(nothing, Vec::new());
}

#[tokio::test]
async fn always_allow_block_and_allow_buckets_match_rows() {
    let v = seed_lines("pd_buckets").await;
    assert_paths_agree("pd_buckets", &v, true).await;
    // Bob is blocked from alice's lines; anonymous falls through to the public allow.
    let bob = v.with_actor(Actor::User {
        user_id: "bob".into(),
    });
    let bob_count = QueryCore::new("pd_buckets".into())
        .count_values(None, &bob, purpose())
        .await
        .unwrap();
    let bob_lines = (0..ROWS).filter(|i| i % 4 == 0 && !PENDING.contains(i));
    assert_eq!(bob_count[0].rows, bob_lines.count() as u64);
    let anon = v.with_actor(Actor::Anonymous);
    let anon_count = QueryCore::new("pd_buckets".into())
        .count_values(None, &anon, purpose())
        .await
        .unwrap();
    assert_eq!(anon_count[0].rows, (ROWS + 1) as u64 - PENDING.len() as u64);
}

#[tokio::test]
async fn rules_without_a_row_filter_load_rows() {
    let v = seed_lines("pd_custom").await;
    assert_paths_agree("pd_custom", &v, false).await;
}

#[tokio::test]
async fn record_owner_fields_push_down() {
    let v = seed_lines("pd_record").await;
    assert_paths_agree("pd_record", &v, true).await;
    let total = QueryCore::new("pd_record".into())
        .sum_values("units", None, &v, purpose())
        .await
        .unwrap();
    assert_eq!(total[0].sum, readable_lines().sum::<i64>());
}

#[tokio::test]
async fn pushed_down_sums_reject_mixed_currencies_like_rows() {
    let mut rows: Vec<_> = (1..4).map(|i| line(i, "pd_mixed")).collect();
    rows.push(json!({
        "id": "eur", "user": "alice", "account": "a1", "units": 1,
        "amount": {"code": "EUR", "amount_minor": 5}, "memo": "x",
    }));
    rows.push(json!({
        "id": "gbp", "user": "alice", "account": "a2", "units": 1,
        "amount": {"code": "GBP", "amount_minor": 5}, "memo": "x",
    }));
    // a2 only mixes currencies through a row pending deletion.
    let v = seed("pd_mixed", rows, &[2]).await;
    for group_by in [Some("account"), None] {
        for path in [None, Some(AggregatePath::Rows)] {
            let err = QueryCore::new("pd_mixed".into())
                .aggregate_values(Some("amount"), group_by, path, &v, purpose())
                .await
                .expect_err("USD and EUR in account a1");
            assert!(matches!(err, Error::Validation(_)), "got {err:?}");
        }
    }
    let a2 = QueryCore::new("pd_mixed".into())
        .where_string("account".into(), StringPredicate::Equals("a2".into()));
    let groups = both(&a2, Some("amount"), Some("account"), &v, true).await;
    assert_eq!(groups[0].currency, Some(CurrencyCode::Gbp));
}
