//! Stack used by nested privacy reads, where a read policy itself queries another table.
//!
//! A Finance receipt read runs a read policy that queries Gauge's `permission`
//! table, whose own read policy queries `finance_account`. Every hop goes through
//! `QueryCore::execute`, entity read privacy and the policy evaluator again, all
//! inside one poll on one worker thread. Debug builds give each `async fn`'s poll
//! a frame that holds its child futures, so a hop's stack cost grows with the size
//! of the futures on that path. This test chains [`HOPS`] such reads on a 2 MiB
//! thread (tokio's default worker stack) and checks what one hop costs.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::any::Any;
use std::cell::RefCell;
use std::sync::{Arc, OnceLock};

use valence_backend_mem::InMemoryBackend;
use valence_core::actor::Actor;
use valence_core::data_use::DataUsePurpose;
use valence_core::evaluator::DEFAULT_IN_MEMORY;
use valence_core::privacy_policies::common::AUTHENTICATED;
use valence_core::query::QueryCore;
use valence_core::schema::{SchemaMetadata, SchemaMetadataInit};
use valence_core::schema_api::{
    Schema, SchemaField, SchemaMeta, SchemaPolicies, SchemaPolicyRule, SchemaPolicyRules,
    SchemaPrivacy,
};
use valence_core::{
    ActorContext, DatabaseBackend, DatabaseEvaluator, PolicyEvaluator, PrivacyOperation, Valence,
};

/// Tables in read order: reading `TABLES[i]` runs a policy that reads `TABLES[i + 1]`.
const TABLES: [&str; 4] = ["sd_hop0", "sd_hop1", "sd_hop2", "sd_hop3"];

/// Nested reads: one fewer than the tables, since the last table's policy reads nothing.
const HOPS: usize = TABLES.len() - 1;

/// Stack one nested read may take in a debug build, in bytes.
///
/// Measured on rustc 1.100: 117,456 bytes per hop before the query layers boxed their
/// child futures, 44,000 after.
const MAX_HOP_BYTES: usize = 64 * 1024;

thread_local! {
    /// Stack address at each evaluator entry, outermost first.
    static MARKS: RefCell<Vec<usize>> = const { RefCell::new(Vec::new()) };
}

#[inline(never)]
fn mark() {
    let local = 0u8;
    let addr = std::ptr::addr_of!(local) as usize;
    MARKS.with(|m| m.borrow_mut().push(addr));
}

/// Read policy for `TABLES[i]`: allows the row when the viewer can read a row of `TABLES[i + 1]`.
#[derive(Debug)]
struct ReadsNext(usize);

static READS_NEXT: [ReadsNext; HOPS] = [ReadsNext(0), ReadsNext(1), ReadsNext(2)];

#[async_trait::async_trait]
impl PolicyEvaluator for ReadsNext {
    fn name(&self) -> &'static str {
        "sd::READS_NEXT"
    }

    async fn evaluate(
        &self,
        _op: PrivacyOperation,
        _record: &serde_json::Value,
        _actor: &dyn ActorContext,
        v: &Valence,
    ) -> valence_core::Result<bool> {
        mark();
        let rows: Vec<serde_json::Value> = QueryCore::new(TABLES[self.0 + 1].to_string())
            .execute(v, purpose())
            .await?;
        Ok(!rows.is_empty())
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

fn schema(table: &str, read: &'static dyn PolicyEvaluator) -> &'static SchemaMetadata {
    let schema = Box::leak(Box::new(Schema {
        name: table.to_string(),
        version: "0.1.0".to_string(),
        databases: vec![DEFAULT_IN_MEMORY.name().to_string()],
        database_evaluator: &DEFAULT_IN_MEMORY,
        privacy: SchemaPrivacy {
            read: "test".to_string(),
            write: "test".to_string(),
        },
        policies: Some(SchemaPolicies {
            read: Some(SchemaPolicyRules {
                allow: vec![SchemaPolicyRule {
                    name: "READ".to_string(),
                    description: None,
                    evaluator: Some(read),
                }],
                ..SchemaPolicyRules::default()
            }),
            ..SchemaPolicies::default()
        }),
        fields: vec![SchemaField::new("id", "string").primary()],
        edges: Vec::new(),
        connections: Vec::new(),
        side_effects: Vec::new(),
        iters: Vec::new(),
        composite_key: Vec::new(),
        retired_fields: Vec::new(),
        indexes: Vec::new(),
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
    METAS[I].get_or_init(|| {
        let read: &'static dyn PolicyEvaluator = match READS_NEXT.get(I) {
            Some(next) => next,
            None => &AUTHENTICATED,
        };
        schema(TABLES[I], read)
    })
}

valence_core::inventory::submit! { SchemaMetadataInit(table_meta::<0>) }
valence_core::inventory::submit! { SchemaMetadataInit(table_meta::<1>) }
valence_core::inventory::submit! { SchemaMetadataInit(table_meta::<2>) }
valence_core::inventory::submit! { SchemaMetadataInit(table_meta::<3>) }

fn purpose() -> DataUsePurpose {
    DataUsePurpose::new(
        r"**Test:** Reads fixture rows through nested read policies to measure the stack each nested read uses. CI and developers running the suite only.",
        file!(),
        line!(),
    )
}

async fn seeded() -> Valence {
    let backend: Arc<dyn DatabaseBackend> = Arc::new(InMemoryBackend::new());
    for table in TABLES {
        backend
            .create_record(table, serde_json::json!({"id": "r1"}))
            .await
            .unwrap();
    }
    Valence::builder()
        .add_backend("default", backend)
        .with_actor(Actor::User {
            user_id: "alice".into(),
        })
        .build()
        .expect("build")
}

#[test]
fn nested_privacy_reads_fit_a_default_worker_stack() {
    let marks = std::thread::Builder::new()
        .name("sd-2mib".into())
        .stack_size(2 * 1024 * 1024)
        .spawn(|| {
            let rt = tokio::runtime::Builder::new_current_thread()
                .build()
                .expect("runtime");
            rt.block_on(async {
                let v = seeded().await;
                let rows: Vec<serde_json::Value> = QueryCore::new(TABLES[0].to_string())
                    .execute(&v, purpose())
                    .await
                    .unwrap();
                assert_eq!(
                    rows.len(),
                    1,
                    "every hop allows, so the outer row is readable"
                );
            });
            MARKS.with(|m| m.borrow().clone())
        })
        .expect("spawn")
        .join()
        .expect("nested reads panicked");

    assert_eq!(marks.len(), HOPS, "one evaluator entry per hop: {marks:?}");
    let hops: Vec<usize> = marks.windows(2).map(|w| w[0] - w[1]).collect();
    println!("stack per nested privacy read (bytes): {hops:?}");
    for bytes in hops {
        assert!(
            bytes <= MAX_HOP_BYTES,
            "a nested privacy read took {bytes} bytes of stack, over {MAX_HOP_BYTES}"
        );
    }
}
