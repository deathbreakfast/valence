//! `sum_values` / `count_values` pushed down to SQL on Postgres return exactly what the
//! row-loading path returns: owner-scoped rows, Read buckets, pending deletions and a
//! field-private group column.
//!
//! Skips when `DATABASE_URL` is unset (local CI without Postgres).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::print_stderr)]

use std::sync::{Arc, OnceLock};

use serde_json::json;
use valence_backend_postgres::PostgresBackend;
use valence_core::actor::Actor;
use valence_core::data_use::DataUsePurpose;
use valence_core::evaluator::DEFAULT_IN_MEMORY;
use valence_core::privacy::PrivacyRule;
use valence_core::privacy_policies::common::{AUTHENTICATED, PUBLIC_READ, SYSTEM_ONLY};
use valence_core::privacy_policies::owner::OWNER_BY_USER_FIELD;
use valence_core::query::{AggregatePath, QueryCore, StringPredicate};
use valence_core::schema::{SchemaMetadata, SchemaMetadataInit};
use valence_core::schema_api::{
    Schema, SchemaField, SchemaMeta, SchemaPolicies, SchemaPolicyRule, SchemaPolicyRules,
    SchemaPrivacy,
};
use valence_core::{DatabaseBackend, DatabaseEvaluator, OwnershipService, Valence};

const TABLES: [&str; 2] = ["pg_agg_lines", "pg_agg_buckets"];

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

fn line_schema(table: &str) -> &'static SchemaMetadata {
    let read = if table == "pg_agg_buckets" {
        SchemaPolicyRules {
            always_allow: rules(&[&OWNER_BY_USER_FIELD]),
            block: rules(&[&AUTHENTICATED]),
            allow: rules(&[&PUBLIC_READ]),
            ..SchemaPolicyRules::default()
        }
    } else {
        SchemaPolicyRules {
            allow: rules(&[&OWNER_BY_USER_FIELD]),
            ..SchemaPolicyRules::default()
        }
    };
    let mut tier = field("tier", "string");
    tier.policies = Some(SchemaPolicies {
        read: Some(SchemaPolicyRules {
            allow: rules(&[&SYSTEM_ONLY]),
            ..SchemaPolicyRules::default()
        }),
        ..SchemaPolicies::default()
    });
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
            read: Some(read),
            create: Some(SchemaPolicyRules {
                allow: rules(&[&AUTHENTICATED]),
                ..SchemaPolicyRules::default()
            }),
            ..SchemaPolicies::default()
        }),
        fields: vec![
            field("id", "string"),
            field("user", "string"),
            field("account", "string"),
            tier,
            field("units", "integer"),
            field("amount", "currency"),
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

fn purpose() -> DataUsePurpose {
    DataUsePurpose::new(
        r"**Test:** Sums and counts seeded ledger lines so the suite can check that SQL and row-by-row aggregation agree on Postgres. CI and developers running the suite only.",
        file!(),
        line!(),
    )
}

const ROWS: i64 = 1200;
const PENDING: [i64; 4] = [1, 3, 6, 700];

fn line_id(i: i64) -> String {
    format!("l{i:05}")
}

/// Seeds `table` once (rows already present are kept, so reruns against a long-lived
/// database see the same data) and returns alice's session.
async fn seed(table: &str) -> Option<Valence> {
    let backend = match PostgresBackend::builder().from_env_defaults().build().await {
        Ok(b) => b,
        Err(e) => {
            eprintln!("postgres connect failed: {e} — skipping");
            return None;
        }
    };
    let backend: Arc<dyn DatabaseBackend> = Arc::new(backend);
    for i in 0..ROWS {
        if backend
            .get_record(table, &line_id(i))
            .await
            .unwrap()
            .is_some()
        {
            continue;
        }
        let owner = if i % 4 == 0 { "bob" } else { "alice" };
        backend
            .create_record(
                table,
                json!({
                    "id": line_id(i),
                    "user": if i % 5 == 0 { format!("user:{owner}") } else { owner.to_string() },
                    "account": format!("a{}", i % 3),
                    "tier": format!("t{}", i % 2),
                    "units": i,
                    "amount": {"code": "USD", "amount_minor": i * 10},
                }),
            )
            .await
            .unwrap();
    }
    let v = Valence::builder()
        .add_backend("default", backend)
        .with_actor(Actor::User {
            user_id: "alice".into(),
        })
        .build()
        .expect("build");
    for &i in &PENDING {
        OwnershipService::mark_pending_deletion(table, &line_id(i), &v)
            .await
            .expect("mark pending");
    }
    Some(v)
}

async fn assert_paths_agree(table: &str, v: &Valence) {
    let actors = [
        Actor::User {
            user_id: "alice".into(),
        },
        Actor::User {
            user_id: "bob".into(),
        },
        Actor::System {
            operation: "aggregate_test".into(),
        },
        Actor::Anonymous,
    ];
    let plain = QueryCore::new(table.into());
    let filtered = plain
        .clone()
        .where_string("account".into(), StringPredicate::Equals("a1".into()));
    for actor in actors {
        let v = v.with_actor(actor);
        for query in [&plain, &filtered] {
            for field in [None, Some("units"), Some("amount")] {
                for group_by in [None, Some("account"), Some("user"), Some("tier")] {
                    let (auto, path) = query
                        .clone()
                        .aggregate_values(field, group_by, None, &v, purpose())
                        .await
                        .unwrap();
                    let (rows, _) = query
                        .clone()
                        .aggregate_values(field, group_by, Some(AggregatePath::Rows), &v, purpose())
                        .await
                        .unwrap();
                    let context = format!("{field:?} by {group_by:?} as {:?}", v.actor());
                    // `tier` is readable by System only, so it never groups in SQL. A
                    // group whose first row is pending reorders under Postgres collation,
                    // which falls back to rows too.
                    if group_by == Some("tier") {
                        assert_eq!(path, AggregatePath::Rows, "{context}");
                    }
                    assert_eq!(auto, rows, "{context}");
                }
            }
        }
    }
}

#[tokio::test]
async fn owner_scoped_totals_match_rows_on_postgres() {
    let Some(v) = seed("pg_agg_lines").await else {
        return;
    };
    assert_paths_agree("pg_agg_lines", &v).await;
    let (_, path) = QueryCore::new("pg_agg_lines".into())
        .aggregate_values(Some("units"), None, None, &v, purpose())
        .await
        .unwrap();
    assert_eq!(path, AggregatePath::Sql);
    // None of bob's groups starts with a pending row, so the grouped currency sum stays in
    // SQL.
    let bob = v.with_actor(Actor::User {
        user_id: "bob".into(),
    });
    let (groups, path) = QueryCore::new("pg_agg_lines".into())
        .aggregate_values(Some("amount"), Some("account"), None, &bob, purpose())
        .await
        .unwrap();
    assert_eq!(path, AggregatePath::Sql);
    assert_eq!(groups.len(), 3);
    let total = QueryCore::new("pg_agg_lines".into())
        .sum_values("units", None, &v, purpose())
        .await
        .unwrap();
    let readable = (0..ROWS).filter(|i| i % 4 != 0 && !PENDING.contains(i));
    assert_eq!(total[0].sum, readable.clone().sum::<i64>());
    assert_eq!(total[0].rows, readable.count() as u64);
}

#[tokio::test]
async fn read_buckets_match_rows_on_postgres() {
    let Some(v) = seed("pg_agg_buckets").await else {
        return;
    };
    assert_paths_agree("pg_agg_buckets", &v).await;
}
