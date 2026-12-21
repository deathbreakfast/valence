//! `DeletionService` acts as its caller: the run table's policies decide what each actor
//! reads and writes.
//!
//! The schema registered here mirrors the shape a host platform gives
//! `valence_deletion_run`: System and the requester read a run, an admin reads every run,
//! an actor may only create runs that name itself, and only System or the admin update.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::{Arc, OnceLock};

use serde_json::json;
use valence_backend_mem::InMemoryBackend;
use valence_core::actor::Actor;
use valence_core::deletion::DeletionService;
use valence_core::error::Error;
use valence_core::evaluator::DEFAULT_IN_MEMORY;
use valence_core::privacy::PrivacyRule;
use valence_core::privacy_policies::common::SYSTEM_ONLY;
use valence_core::schema::{SchemaMetadata, SchemaMetadataInit};
use valence_core::schema_api::{
    Schema, SchemaField, SchemaMeta, SchemaPolicies, SchemaPolicyRule, SchemaPolicyRules,
    SchemaPrivacy,
};
use valence_core::{DatabaseBackend, DatabaseEvaluator, Valence};

const ADMIN: &str = "ops-lead";

/// The record's `requested_by` (an actor JSON string) names the viewer.
fn requested_by_viewer(record: &serde_json::Value, viewer: &Actor) -> bool {
    let Some(stored) = record.get("requested_by").and_then(|v| v.as_str()) else {
        return false;
    };
    let Ok(requester) = serde_json::from_str::<Actor>(stored) else {
        return false;
    };
    match (&requester, viewer) {
        (Actor::User { user_id: a }, Actor::User { user_id: b }) => a == b,
        _ => false,
    }
}

const REQUESTED_BY_VIEWER: PrivacyRule = PrivacyRule {
    name: "requested_by_viewer",
    description: None,
    check: requested_by_viewer,
};

const TEST_ADMIN: PrivacyRule = PrivacyRule {
    name: "test_admin",
    description: None,
    check: |_record, viewer| viewer.user_id() == Some(ADMIN),
};

fn rule(r: &'static PrivacyRule) -> SchemaPolicyRule {
    SchemaPolicyRule {
        name: r.name.to_string(),
        description: None,
        evaluator: Some(r),
    }
}

fn allow(rules: &[&'static PrivacyRule]) -> Option<SchemaPolicyRules> {
    Some(SchemaPolicyRules {
        allow: rules.iter().map(|r| rule(r)).collect(),
        ..SchemaPolicyRules::default()
    })
}

fn field(name: &str, primary: bool) -> SchemaField {
    let mut f = SchemaField::new(name, "string");
    f.primary = primary;
    f.nullable = !primary;
    f
}

fn run_schema() -> &'static SchemaMetadata {
    static META: OnceLock<&'static SchemaMetadata> = OnceLock::new();
    META.get_or_init(|| {
        let schema: &'static Schema = Box::leak(Box::new(Schema {
            name: "valence_deletion_run".to_string(),
            version: "0.1.0".to_string(),
            databases: vec![DEFAULT_IN_MEMORY.name().to_string()],
            database_evaluator: &DEFAULT_IN_MEMORY,
            privacy: SchemaPrivacy {
                read: "test".to_string(),
                write: "test".to_string(),
            },
            policies: Some(SchemaPolicies {
                read: allow(&[&SYSTEM_ONLY, &REQUESTED_BY_VIEWER, &TEST_ADMIN]),
                create: allow(&[&SYSTEM_ONLY, &REQUESTED_BY_VIEWER, &TEST_ADMIN]),
                update: allow(&[&SYSTEM_ONLY, &TEST_ADMIN]),
                delete: allow(&[&SYSTEM_ONLY]),
            }),
            fields: [
                "id",
                "root_table",
                "root_record_id",
                "status",
                "requested_by",
                "requested_at",
                "total_steps",
                "completed_steps",
                "failed_steps",
                "cancel_reason",
            ]
            .iter()
            .map(|name| field(name, *name == "id"))
            .collect(),
            edges: Vec::new(),
            connections: Vec::new(),
            side_effects: Vec::new(),
            iters: Vec::new(),
            composite_key: Vec::new(),
            indexes: Vec::new(),
            traits: Vec::new(),
            retired_fields: Vec::new(),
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
    })
}

valence_core::inventory::submit!(SchemaMetadataInit(run_schema));

fn user(id: &str) -> Actor {
    Actor::User {
        user_id: id.to_string(),
    }
}

fn handle(backend: &Arc<dyn DatabaseBackend>, actor: Actor) -> Valence {
    Valence::builder()
        .add_backend("default", Arc::clone(backend))
        .with_actor(actor)
        .build()
        .expect("build")
}

fn backend() -> Arc<dyn DatabaseBackend> {
    Arc::new(InMemoryBackend::new())
}

async fn queue_for(backend: &Arc<dyn DatabaseBackend>, who: &str, record: &str) -> String {
    let v = handle(backend, user(who));
    DeletionService::create_run(
        "demo_note",
        record,
        serde_json::to_value(v.actor()).unwrap(),
        &v,
    )
    .await
    .expect("requester creates its own run")
}

#[tokio::test]
async fn get_run_json_requester_happy() {
    let b = backend();
    let run_id = queue_for(&b, "alice", "n1").await;
    let run = DeletionService::get_run_json(&run_id, &handle(&b, user("alice")))
        .await
        .unwrap()
        .expect("requester sees its run");
    assert_eq!(run["root_record_id"], "n1");
    assert_eq!(run["status"], "queued");
    assert_eq!(run["requested_by"], r#"{"User":{"user_id":"alice"}}"#);
}

#[tokio::test]
async fn get_run_json_other_member_none_sad() {
    let b = backend();
    let run_id = queue_for(&b, "alice", "n1").await;
    let seen = DeletionService::get_run_json(&run_id, &handle(&b, user("bob")))
        .await
        .unwrap();
    assert!(seen.is_none(), "another member must not see alice's run");
}

#[tokio::test]
async fn list_runs_recent_filters_to_viewer() {
    let b = backend();
    let alices = queue_for(&b, "alice", "n1").await;
    let bobs = queue_for(&b, "bob", "n2").await;

    let ids = |rows: Vec<serde_json::Value>| {
        let mut ids: Vec<String> = rows
            .iter()
            .filter_map(|r| {
                r["id"]
                    .as_str()
                    .map(|s| s.trim_start_matches("valence_deletion_run:").to_string())
            })
            .collect();
        ids.sort();
        ids
    };

    let alice_view = DeletionService::list_runs_recent(50, &handle(&b, user("alice")))
        .await
        .unwrap();
    assert_eq!(ids(alice_view), vec![alices.clone()]);

    let mut both = vec![alices.clone(), bobs.clone()];
    both.sort();
    let admin_view = DeletionService::list_runs_recent(50, &handle(&b, user(ADMIN)))
        .await
        .unwrap();
    assert_eq!(ids(admin_view), both);

    let anon_view = DeletionService::list_runs_recent(50, &handle(&b, Actor::Anonymous))
        .await
        .unwrap();
    assert_eq!(anon_view, Vec::<serde_json::Value>::new());
}

#[tokio::test]
async fn list_runs_for_record_and_schema_filter_to_viewer() {
    let b = backend();
    queue_for(&b, "alice", "n1").await;
    let bob = handle(&b, user("bob"));
    assert_eq!(
        DeletionService::list_runs_for_record("demo_note", "n1", &bob)
            .await
            .unwrap(),
        Vec::<serde_json::Value>::new()
    );
    assert_eq!(
        DeletionService::list_runs_for_schema("demo_note", &bob)
            .await
            .unwrap(),
        Vec::<serde_json::Value>::new()
    );
    let alice = handle(&b, user("alice"));
    assert_eq!(
        DeletionService::list_runs_for_record("demo_note", "n1", &alice)
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn count_active_runs_counts_only_visible_runs() {
    let b = backend();
    queue_for(&b, "alice", "n1").await;
    queue_for(&b, "alice", "n2").await;
    let requested_by = r#"{"User":{"user_id":"alice"}}"#;

    let own =
        DeletionService::count_active_runs_for_requester(requested_by, &handle(&b, user("alice")))
            .await
            .unwrap();
    assert_eq!(own, 2);

    let other =
        DeletionService::count_active_runs_for_requester(requested_by, &handle(&b, user("bob")))
            .await
            .unwrap();
    assert_eq!(other, 0, "bob can't count alice's runs");

    let admin =
        DeletionService::count_active_runs_for_requester(requested_by, &handle(&b, user(ADMIN)))
            .await
            .unwrap();
    assert_eq!(admin, 2);
}

#[tokio::test]
async fn create_run_for_other_actor_denied_sad() {
    let b = backend();
    let bob = handle(&b, user("bob"));
    let err = DeletionService::create_run(
        "demo_note",
        "n1",
        serde_json::to_value(user("alice")).unwrap(),
        &bob,
    )
    .await
    .unwrap_err();
    assert!(matches!(err, Error::Privacy(_)), "got {err:?}");

    let system = handle(
        &b,
        Actor::System {
            operation: "test".into(),
        },
    );
    assert_eq!(
        DeletionService::list_runs_recent(50, &system)
            .await
            .unwrap(),
        Vec::<serde_json::Value>::new(),
        "no row was written"
    );
}

#[tokio::test]
async fn merge_run_admin_happy_and_requester_denied_sad() {
    let b = backend();
    let run_id = queue_for(&b, "alice", "n1").await;

    let err = DeletionService::merge_run(
        &run_id,
        json!({"status": "cancelled", "cancel_reason": "mine"}),
        &handle(&b, user("alice")),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, Error::Privacy(_)), "got {err:?}");

    let system = handle(
        &b,
        Actor::System {
            operation: "test".into(),
        },
    );
    let unchanged = DeletionService::get_run_json(&run_id, &system)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(unchanged["status"], "queued");

    DeletionService::merge_run(
        &run_id,
        json!({"status": "cancelled", "cancel_reason": "duplicate request"}),
        &handle(&b, user(ADMIN)),
    )
    .await
    .unwrap();
    let after = DeletionService::get_run_json(&run_id, &system)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after["status"], "cancelled");
    assert_eq!(after["cancel_reason"], "duplicate request");
}

#[tokio::test]
async fn merge_run_unknown_is_not_found() {
    let b = backend();
    let system = handle(
        &b,
        Actor::System {
            operation: "test".into(),
        },
    );
    let err = DeletionService::merge_run("missing", json!({"status": "failed"}), &system)
        .await
        .unwrap_err();
    assert!(matches!(err, Error::NotFound(_)), "got {err:?}");
}

#[test]
fn service_source_never_switches_to_system() {
    let src = include_str!("../src/deletion/service.rs");
    assert!(
        !src.contains("with_actor("),
        "DeletionService must act as its caller, never rebind the actor"
    );
}
