//! A stand-in `valence_deletion_run` schema for tests and examples that queue deletes without
//! the host platform that normally registers it.

use crate::actor::Actor;
use crate::evaluator::DEFAULT_IN_MEMORY;
use crate::privacy::PrivacyRule;
use crate::privacy_policies::common::SYSTEM_ONLY;
use crate::schema::{SchemaMetadata, SchemaRegistry};
use crate::schema_api::{
    Schema, SchemaField, SchemaMeta, SchemaPolicies, SchemaPolicyRule, SchemaPolicyRules,
    SchemaPrivacy,
};
use crate::DatabaseEvaluator;

/// The run's `requested_by` actor JSON names the viewer (same user, or same service user).
fn requested_by_viewer(record: &serde_json::Value, viewer: &Actor) -> bool {
    record
        .get("requested_by")
        .and_then(serde_json::Value::as_str)
        .and_then(|s| serde_json::from_str::<Actor>(s).ok())
        .is_some_and(|requester| match (&requester, viewer) {
            (Actor::User { user_id: a }, Actor::User { user_id: b }) => a == b,
            (Actor::ServiceUser { service_name: a }, Actor::ServiceUser { service_name: b }) => {
                a == b
            }
            _ => false,
        })
}

static REQUESTED_BY_VIEWER: PrivacyRule = PrivacyRule {
    name: "requested_by_viewer",
    description: Some("Requester reads and creates its own runs"),
    check: requested_by_viewer,
};

const STRING_FIELDS: &[&str] = &[
    "id",
    "root_table",
    "root_record_id",
    "status",
    "requested_by",
    "requested_at",
    "started_at",
    "completed_at",
    "error_message",
    "failure_kind",
    "failure_table",
    "failure_message",
    "cancelled_by",
    "cancelled_at",
    "cancel_reason",
    "retried_by",
    "retried_at",
    "reason",
    "ticket",
    "due_at",
];
const INTEGER_FIELDS: &[&str] = &["total_steps", "completed_steps", "failed_steps"];

/// Register a `valence_deletion_run` schema shaped like the host platform's: System and the
/// requester read a run, an actor may only create runs naming itself, and only System updates
/// or deletes them.
///
/// Queued deletes write a run through [`DeletionService`](super::DeletionService), which
/// refuses with `NotFound` while no run schema is registered. Hosts get the schema from
/// the host platform crate; call this in tests and examples that run without it. Calling it again
/// re-registers the same overlay.
#[doc(hidden)]
pub fn register_deletion_run_schema_for_tests() {
    let allow = |rules: &[&'static PrivacyRule]| {
        Some(SchemaPolicyRules {
            allow: rules
                .iter()
                .map(|r| SchemaPolicyRule {
                    name: r.name.to_string(),
                    description: None,
                    evaluator: Some(*r),
                })
                .collect(),
            ..SchemaPolicyRules::default()
        })
    };
    let field = |name: &str, field_type: &str| SchemaField {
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
    };
    let fields = STRING_FIELDS
        .iter()
        .map(|n| field(n, "string"))
        .chain(INTEGER_FIELDS.iter().map(|n| field(n, "integer")))
        .collect();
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
            read: allow(&[&SYSTEM_ONLY, &REQUESTED_BY_VIEWER]),
            create: allow(&[&SYSTEM_ONLY, &REQUESTED_BY_VIEWER]),
            update: allow(&[&SYSTEM_ONLY]),
            delete: allow(&[&SYSTEM_ONLY]),
        }),
        fields,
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
    SchemaRegistry::register_overlay(Box::leak(Box::new(SchemaMetadata::from_schema(schema))));
}
