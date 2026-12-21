//! TM-1..TM-7 — synchronous `delete_entity_now` / prepare path (in-memory).

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::json;
use valence_backend_mem::InMemoryBackend;
use valence_core::actor::Actor;
use valence_core::compiled_query::CompiledQuery;
use valence_core::data_use::DataUsePurpose;
use valence_core::deletion::dag::{DeletionAction, DeletionDag};
use valence_core::deletion::{
    delete_entity_now, normalize_record_id_for_deletion, prepare_deletion,
    DeleteSideEffectDescriptor, DeletionMode, PreparedDeletion,
};
use valence_core::error::{Error, Result as VResult};
use valence_core::evaluator::DEFAULT_IN_MEMORY;
use valence_core::owner_ref::OwnerRef;
use valence_core::ownership::OwnershipService;
use valence_core::privacy::PrivacyRule;
use valence_core::privacy_policies::common::{AUTHENTICATED, PUBLIC_READ, SYSTEM_ONLY};
use valence_core::query::QueryCore;
use valence_core::read_cache;
use valence_core::record_id::RecordId;
use valence_core::schema::{SchemaMetadata, SchemaRegistry};
use valence_core::schema_api::{
    Schema, SchemaConnection, SchemaMeta, SchemaPolicies, SchemaPolicyRule, SchemaPolicyRules,
    SchemaPrivacy,
};
use valence_core::{DatabaseBackend, DatabaseEvaluator, Valence};

fn leak_schema(schema: Schema) -> &'static Schema {
    Box::leak(Box::new(schema))
}

fn public_delete_schema(name: &str, connections: Vec<SchemaConnection>) -> &'static SchemaMetadata {
    schema_with_policies(name, connections, &PUBLIC_READ, "PUBLIC", None)
}

fn schema_with_policies(
    name: &str,
    connections: Vec<SchemaConnection>,
    delete_eval: &'static PrivacyRule,
    delete_name: &str,
    read_eval: Option<&'static PrivacyRule>,
) -> &'static SchemaMetadata {
    let read_rules = read_eval.map(|ev| SchemaPolicyRules {
        allow: vec![SchemaPolicyRule {
            name: "READ".into(),
            description: None,
            evaluator: Some(ev),
        }],
        ..SchemaPolicyRules::default()
    });
    let schema = leak_schema(Schema {
        name: name.to_string(),
        version: "0.1.0".to_string(),
        databases: vec![DEFAULT_IN_MEMORY.name().to_string()],
        database_evaluator: &DEFAULT_IN_MEMORY,
        privacy: SchemaPrivacy {
            read: "t".into(),
            write: "t".into(),
        },
        policies: Some(SchemaPolicies {
            read: read_rules,
            delete: Some(SchemaPolicyRules {
                allow: vec![SchemaPolicyRule {
                    name: delete_name.into(),
                    description: None,
                    evaluator: Some(delete_eval),
                }],
                ..SchemaPolicyRules::default()
            }),
            ..SchemaPolicies::default()
        }),
        fields: vec![],
        edges: Vec::new(),
        connections,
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
            retention: "1d".into(),
            row_count: 0,
            owner: "t".into(),
            description: None,

            repository: "https://github.com/unified-field-dev/valence".to_string(),
        },
    });
    Box::leak(Box::new(SchemaMetadata::from_schema(schema)))
}

fn has_many(name: &str, from: &str, to: &str, reverse: &str, on_delete: &str) -> SchemaConnection {
    SchemaConnection {
        name: name.into(),
        from_table: from.into(),
        from_field: "id".into(),
        to_table: to.into(),
        cardinality: "HasMany".into(),
        required: false,
        on_delete: on_delete.into(),
        label: name.into(),
        model_path: None,
        reverse_field: Some(reverse.into()),
        edge_table: None,
        edge_policy: None,
        target_trait: None,
    }
}

fn m2m(name: &str, from: &str, to: &str, edge: &str, on_delete: &str) -> SchemaConnection {
    SchemaConnection {
        name: name.into(),
        from_table: from.into(),
        from_field: "id".into(),
        to_table: to.into(),
        cardinality: "ManyToMany".into(),
        required: false,
        on_delete: on_delete.into(),
        label: name.into(),
        model_path: None,
        reverse_field: None,
        edge_table: Some(edge.into()),
        edge_policy: None,
        target_trait: None,
    }
}

fn mem_valence(actor: Actor) -> (Valence, Arc<dyn DatabaseBackend>) {
    let backend: Arc<dyn DatabaseBackend> = Arc::new(InMemoryBackend::new());
    let v = Valence::builder()
        .add_backend("default", Arc::clone(&backend))
        .with_actor(actor)
        .build()
        .expect("build");
    (v, backend)
}

fn ensure_dn_schemas() {
    let reg = SchemaRegistry::global();
    for table in [
        "dn_root",
        "dn_child",
        "dn_ref",
        "dn_peer",
        "dn_priv_p",
        "dn_priv_c",
        "dn_once_p",
        "dn_once_c",
        "dn_secret",
        "dn_restrict_p",
        "dn_restrict_c",
        "dn_id",
        "dn_pgp",
        "dn_pending",
        "dn_pending_q",
        "dn_missing",
        "dn_se",
        "dn_own",
        "dn_fault_p",
        "dn_fault_c",
    ] {
        assert!(
            reg.get_schema(table).is_some(),
            "delete_now schema {table} missing from SchemaRegistry::global (inventory link?)"
        );
    }
}

static DN_SE_CALLS: AtomicUsize = AtomicUsize::new(0);
static DN_FAULT_SE_CALLS: AtomicUsize = AtomicUsize::new(0);

fn dn_se_dispatch(
    _v: Valence,
    _row: serde_json::Value,
) -> Pin<Box<dyn std::future::Future<Output = ()> + Send + 'static>> {
    Box::pin(async move {
        DN_SE_CALLS.fetch_add(1, Ordering::SeqCst);
    })
}

fn dn_fault_se_dispatch(
    _v: Valence,
    _row: serde_json::Value,
) -> Pin<Box<dyn std::future::Future<Output = ()> + Send + 'static>> {
    Box::pin(async move {
        DN_FAULT_SE_CALLS.fetch_add(1, Ordering::SeqCst);
    })
}

valence_core::inventory::submit! {
    DeleteSideEffectDescriptor {
        table_name: "dn_se",
        dispatch: dn_se_dispatch,
    }
}

valence_core::inventory::submit! {
    DeleteSideEffectDescriptor {
        table_name: "dn_fault_p",
        dispatch: dn_fault_se_dispatch,
    }
}

/// Fails the Nth `delete_record` (1-based) when `fail_on` is non-zero.
#[derive(Debug)]
struct FailNthDelete {
    inner: Arc<dyn DatabaseBackend>,
    deletes: AtomicUsize,
    /// 1-based delete index to fail; `0` disables injection.
    fail_on: AtomicUsize,
}

#[async_trait]
impl DatabaseBackend for FailNthDelete {
    fn engine_id(&self) -> &'static str {
        self.inner.engine_id()
    }

    fn capabilities(&self) -> valence_core::backend::BackendCapabilities {
        self.inner.capabilities()
    }

    async fn execute_compiled_query(
        &self,
        compiled: &CompiledQuery,
    ) -> VResult<Vec<serde_json::Value>> {
        self.inner.execute_compiled_query(compiled).await
    }

    async fn get_record(&self, table: &str, id: &str) -> VResult<Option<serde_json::Value>> {
        self.inner.get_record(table, id).await
    }

    async fn create_record(
        &self,
        table: &str,
        content: serde_json::Value,
    ) -> VResult<serde_json::Value> {
        self.inner.create_record(table, content).await
    }

    async fn update_record(
        &self,
        table: &str,
        id: &str,
        content: serde_json::Value,
    ) -> VResult<serde_json::Value> {
        self.inner.update_record(table, id, content).await
    }

    async fn merge_record(
        &self,
        table: &str,
        id: &str,
        patch: serde_json::Value,
    ) -> VResult<serde_json::Value> {
        self.inner.merge_record(table, id, patch).await
    }

    async fn upsert_record(
        &self,
        table: &str,
        id: &str,
        content: serde_json::Value,
    ) -> VResult<serde_json::Value> {
        self.inner.upsert_record(table, id, content).await
    }

    async fn delete_record(&self, table: &str, id: &str) -> VResult<()> {
        let fail_on = self.fail_on.load(Ordering::SeqCst);
        if fail_on > 0 {
            let n = self.deletes.fetch_add(1, Ordering::SeqCst) + 1;
            if n == fail_on {
                return Err(Error::database(format!(
                    "injected delete failure at {table}:{id}"
                )));
            }
        }
        self.inner.delete_record(table, id).await
    }

    async fn relate_edge(&self, from: &RecordId, edge_table: &str, to: &RecordId) -> VResult<()> {
        self.inner.relate_edge(from, edge_table, to).await
    }

    async fn unrelate_edge(&self, from: &RecordId, edge_table: &str, to: &RecordId) -> VResult<()> {
        self.inner.unrelate_edge(from, edge_table, to).await
    }

    async fn get_edge_targets(&self, from: &RecordId, edge_table: &str) -> VResult<Vec<RecordId>> {
        self.inner.get_edge_targets(from, edge_table).await
    }

    async fn get_edge_sources(&self, to: &RecordId, edge_table: &str) -> VResult<Vec<RecordId>> {
        self.inner.get_edge_sources(to, edge_table).await
    }
}

// --- Inventory schemas (global registry for prepare_deletion / delete_entity_now) ---

valence_core::inventory::submit! {
    valence_core::schema::SchemaMetadataInit(|| {
        public_delete_schema(
            "dn_root",
            vec![
                has_many("kids", "dn_root", "dn_child", "parent_id", "Cascade"),
                has_many("refs", "dn_root", "dn_ref", "parent_id", "SetNull"),
                m2m("tags", "dn_root", "dn_peer", "dn_root_peer", "SetNull"),
            ],
        )
    })
}
valence_core::inventory::submit! {
    valence_core::schema::SchemaMetadataInit(|| public_delete_schema("dn_child", vec![]))
}
valence_core::inventory::submit! {
    valence_core::schema::SchemaMetadataInit(|| public_delete_schema("dn_ref", vec![]))
}
valence_core::inventory::submit! {
    valence_core::schema::SchemaMetadataInit(|| public_delete_schema("dn_peer", vec![]))
}

valence_core::inventory::submit! {
    valence_core::schema::SchemaMetadataInit(|| {
        public_delete_schema(
            "dn_priv_p",
            vec![has_many(
                "kids",
                "dn_priv_p",
                "dn_priv_c",
                "parent_id",
                "Cascade",
            )],
        )
    })
}
static DN_ONCE_CHECKS: AtomicUsize = AtomicUsize::new(0);

fn dn_once_check(_record: &serde_json::Value, _viewer: &Actor) -> bool {
    DN_ONCE_CHECKS.fetch_add(1, Ordering::SeqCst);
    true
}

static DN_ONCE_RULE: PrivacyRule = PrivacyRule {
    name: "DN_ONCE",
    description: None,
    check: dn_once_check,
};

valence_core::inventory::submit! {
    valence_core::schema::SchemaMetadataInit(|| {
        schema_with_policies(
            "dn_once_p",
            vec![has_many("kids", "dn_once_p", "dn_once_c", "parent_id", "Cascade")],
            &DN_ONCE_RULE,
            "DN_ONCE",
            None,
        )
    })
}
valence_core::inventory::submit! {
    valence_core::schema::SchemaMetadataInit(|| public_delete_schema("dn_once_c", vec![]))
}

valence_core::inventory::submit! {
    valence_core::schema::SchemaMetadataInit(|| {
        schema_with_policies("dn_priv_c", vec![], &SYSTEM_ONLY, "SYSTEM_ONLY", None)
    })
}

valence_core::inventory::submit! {
    valence_core::schema::SchemaMetadataInit(|| {
        schema_with_policies(
            "dn_secret",
            vec![],
            &AUTHENTICATED,
            "AUTHENTICATED",
            Some(&SYSTEM_ONLY),
        )
    })
}

valence_core::inventory::submit! {
    valence_core::schema::SchemaMetadataInit(|| {
        public_delete_schema(
            "dn_restrict_p",
            vec![has_many(
                "kids",
                "dn_restrict_p",
                "dn_restrict_c",
                "parent_id",
                "Restrict",
            )],
        )
    })
}
valence_core::inventory::submit! {
    valence_core::schema::SchemaMetadataInit(|| public_delete_schema("dn_restrict_c", vec![]))
}

valence_core::inventory::submit! {
    valence_core::schema::SchemaMetadataInit(|| public_delete_schema("dn_id", vec![]))
}
valence_core::inventory::submit! {
    valence_core::schema::SchemaMetadataInit(|| public_delete_schema("dn_pgp", vec![]))
}
valence_core::inventory::submit! {
    valence_core::schema::SchemaMetadataInit(|| public_delete_schema("dn_pending", vec![]))
}
valence_core::inventory::submit! {
    valence_core::schema::SchemaMetadataInit(|| {
        schema_with_policies("dn_pending_q", vec![], &PUBLIC_READ, "PUBLIC", Some(&PUBLIC_READ))
    })
}
valence_core::inventory::submit! {
    valence_core::schema::SchemaMetadataInit(|| public_delete_schema("dn_missing", vec![]))
}
valence_core::inventory::submit! {
    valence_core::schema::SchemaMetadataInit(|| public_delete_schema("dn_se", vec![]))
}
valence_core::inventory::submit! {
    valence_core::schema::SchemaMetadataInit(|| public_delete_schema("dn_own", vec![]))
}
valence_core::inventory::submit! {
    valence_core::schema::SchemaMetadataInit(|| {
        public_delete_schema(
            "dn_fault_p",
            vec![has_many(
                "kids",
                "dn_fault_p",
                "dn_fault_c",
                "parent_id",
                "Cascade",
            )],
        )
    })
}
valence_core::inventory::submit! {
    valence_core::schema::SchemaMetadataInit(|| public_delete_schema("dn_fault_c", vec![]))
}

#[tokio::test]
async fn delete_now_cascades_children_and_removes_root() {
    ensure_dn_schemas();
    let (v, backend) = mem_valence(Actor::User {
        user_id: "u1".into(),
    });
    backend
        .create_record("dn_root", json!({"id": "p1", "name": "root"}))
        .await
        .unwrap();
    backend
        .create_record("dn_child", json!({"id": "c1", "parent_id": "dn_root:p1"}))
        .await
        .unwrap();
    backend
        .create_record(
            "dn_ref",
            json!({"id": "r1", "parent_id": "dn_root:p1", "name": "keep"}),
        )
        .await
        .unwrap();
    backend
        .create_record("dn_peer", json!({"id": "t1"}))
        .await
        .unwrap();
    let from = RecordId::new("dn_root", "p1");
    let to = RecordId::new("dn_peer", "t1");
    v.relate_edge(
        "dn_root_peer",
        &from,
        &to,
        DataUsePurpose::new(
            r"**Test:** Creates a fixture ManyToMany edge so delete_now can prove RemoveEdge clears links. CI and developers running the suite only.",
            file!(),
            line!(),
        ),
    )
    .await
    .unwrap();

    delete_entity_now("dn_root", "p1", &v)
        .await
        .expect("cascade delete_now");

    assert!(QueryCore::get_stored_record_json("dn_root", "p1", &v, DataUsePurpose::new(r"**Test:** Reloads fixture rows by id so the Valence suite can assert presence, absence, or field state after deletion and privacy scenarios. CI and developers running the suite only.", file!(), line!()))
        .await
        .unwrap()
        .is_none());
    assert!(QueryCore::get_stored_record_json("dn_child", "c1", &v, DataUsePurpose::new(r"**Test:** Reloads fixture rows by id so the Valence suite can assert presence, absence, or field state after deletion and privacy scenarios. CI and developers running the suite only.", file!(), line!()))
        .await
        .unwrap()
        .is_none());
    let referrer = QueryCore::get_stored_record_json("dn_ref", "r1", &v, DataUsePurpose::new(r"**Test:** Reloads fixture rows by id so the Valence suite can assert presence, absence, or field state after deletion and privacy scenarios. CI and developers running the suite only.", file!(), line!()))
        .await
        .unwrap()
        .expect("SetNull row remains");
    assert!(referrer.get("parent_id").unwrap().is_null());
    assert_eq!(referrer.get("name").and_then(|x| x.as_str()), Some("keep"));
    assert_eq!(
        backend
            .get_edge_targets(&from, "dn_root_peer")
            .await
            .unwrap(),
        Vec::<valence_core::RecordId>::new()
    );
    assert!(QueryCore::get_stored_record_json("dn_peer", "t1", &v, DataUsePurpose::new(r"**Test:** Reloads fixture rows by id so the Valence suite can assert presence, absence, or field state after deletion and privacy scenarios. CI and developers running the suite only.", file!(), line!()))
        .await
        .unwrap()
        .is_some());
}

/// Children apply first, so a root's Delete policy must run once, against the
/// pre-delete state in `prepare_deletion`, and not again after its cascade.
#[tokio::test]
async fn delete_now_checks_root_delete_once_before_its_cascade() {
    ensure_dn_schemas();
    let (v, backend) = mem_valence(Actor::User {
        user_id: "u1".into(),
    });
    backend
        .create_record("dn_once_p", json!({"id": "p1"}))
        .await
        .unwrap();
    backend
        .create_record(
            "dn_once_c",
            json!({"id": "c1", "parent_id": "dn_once_p:p1"}),
        )
        .await
        .unwrap();
    // The checks the up-front authorization makes on its own.
    DN_ONCE_CHECKS.store(0, Ordering::SeqCst);
    let prepared = prepare_deletion("dn_once_p", "p1", DeletionMode::Now, &v)
        .await
        .unwrap();
    assert!(matches!(prepared, PreparedDeletion::Ready { .. }));
    let prepare_checks = DN_ONCE_CHECKS.load(Ordering::SeqCst);
    assert!(prepare_checks >= 1, "prepare checks the root");

    DN_ONCE_CHECKS.store(0, Ordering::SeqCst);
    delete_entity_now("dn_once_p", "p1", &v).await.unwrap();

    assert_eq!(
        DN_ONCE_CHECKS.load(Ordering::SeqCst),
        prepare_checks,
        "applying the DAG adds no Delete check after the cascade"
    );
    assert!(backend
        .get_record("dn_once_p", "p1")
        .await
        .unwrap()
        .is_none());
    assert!(backend
        .get_record("dn_once_c", "c1")
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn delete_now_child_privacy_denial_changes_nothing() {
    ensure_dn_schemas();
    let (v, backend) = mem_valence(Actor::User {
        user_id: "u1".into(),
    });
    backend
        .create_record("dn_priv_p", json!({"id": "p1"}))
        .await
        .unwrap();
    backend
        .create_record(
            "dn_priv_c",
            json!({"id": "c1", "parent_id": "dn_priv_p:p1"}),
        )
        .await
        .unwrap();

    let err = delete_entity_now("dn_priv_p", "p1", &v)
        .await
        .expect_err("child SYSTEM_ONLY delete must deny");
    assert!(
        matches!(err, Error::Privacy(ref m) if m.contains("dn_priv_c")),
        "got {err:?}"
    );

    assert!(QueryCore::get_stored_record_json("dn_priv_p", "p1", &v, DataUsePurpose::new(r"**Test:** Reloads fixture rows by id so the Valence suite can assert presence, absence, or field state after deletion and privacy scenarios. CI and developers running the suite only.", file!(), line!()))
        .await
        .unwrap()
        .is_some());
    assert!(QueryCore::get_stored_record_json("dn_priv_c", "c1", &v, DataUsePurpose::new(r"**Test:** Reloads fixture rows by id so the Valence suite can assert presence, absence, or field state after deletion and privacy scenarios. CI and developers running the suite only.", file!(), line!()))
        .await
        .unwrap()
        .is_some());
}

#[tokio::test]
async fn delete_now_does_not_require_read_when_delete_allows() {
    ensure_dn_schemas();
    let (v, backend) = mem_valence(Actor::User {
        user_id: "cleaner".into(),
    });
    backend
        .create_record("dn_secret", json!({"id": "s1", "secret": "x"}))
        .await
        .unwrap();

    delete_entity_now("dn_secret", "s1", &v)
        .await
        .expect("Delete-allow + Read-deny");
    assert!(QueryCore::get_stored_record_json("dn_secret", "s1", &v, DataUsePurpose::new(r"**Test:** Reloads fixture rows by id so the Valence suite can assert presence, absence, or field state after deletion and privacy scenarios. CI and developers running the suite only.", file!(), line!()))
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn delete_now_restrict_violation_changes_nothing() {
    ensure_dn_schemas();
    let (v, backend) = mem_valence(Actor::User {
        user_id: "u1".into(),
    });
    backend
        .create_record("dn_restrict_p", json!({"id": "p1"}))
        .await
        .unwrap();
    backend
        .create_record(
            "dn_restrict_c",
            json!({"id": "c1", "parent_id": "dn_restrict_p:p1"}),
        )
        .await
        .unwrap();

    let err = delete_entity_now("dn_restrict_p", "p1", &v)
        .await
        .expect_err("Restrict must block");
    assert!(
        matches!(err, Error::Validation(ref m) if m.to_lowercase().contains("restrict")),
        "got {err:?}"
    );

    assert!(QueryCore::get_stored_record_json("dn_restrict_p", "p1", &v, DataUsePurpose::new(r"**Test:** Reloads fixture rows by id so the Valence suite can assert presence, absence, or field state after deletion and privacy scenarios. CI and developers running the suite only.", file!(), line!()))
        .await
        .unwrap()
        .is_some());
    assert!(QueryCore::get_stored_record_json("dn_restrict_c", "c1", &v, DataUsePurpose::new(r"**Test:** Reloads fixture rows by id so the Valence suite can assert presence, absence, or field state after deletion and privacy scenarios. CI and developers running the suite only.", file!(), line!()))
        .await
        .unwrap()
        .is_some());
}

#[tokio::test]
async fn delete_now_uses_dag_execution_order() {
    ensure_dn_schemas();
    let (v, backend) = mem_valence(Actor::User {
        user_id: "u1".into(),
    });
    backend
        .create_record("dn_root", json!({"id": "ord1"}))
        .await
        .unwrap();
    backend
        .create_record(
            "dn_child",
            json!({"id": "oc1", "parent_id": "dn_root:ord1"}),
        )
        .await
        .unwrap();
    backend
        .create_record("dn_ref", json!({"id": "or1", "parent_id": "dn_root:ord1"}))
        .await
        .unwrap();
    backend
        .create_record("dn_peer", json!({"id": "ot1"}))
        .await
        .unwrap();
    let from = RecordId::new("dn_root", "ord1");
    let to = RecordId::new("dn_peer", "ot1");
    v.relate_edge(
        "dn_root_peer",
        &from,
        &to,
        DataUsePurpose::new(
            r"**Test:** Creates a fixture ManyToMany edge so delete_now can prove RemoveEdge clears links. CI and developers running the suite only.",
            file!(),
            line!(),
        ),
    )
    .await
    .unwrap();

    let PreparedDeletion::Ready { dag, .. } =
        prepare_deletion("dn_root", "ord1", DeletionMode::Now, &v)
            .await
            .expect("prepare")
    else {
        panic!("expected Ready DAG");
    };

    let mut expected = dag.nodes.clone();
    DeletionDag::sort_for_execution(&mut expected);
    assert_eq!(
        dag.nodes.len(),
        expected.len(),
        "prepared DAG should already be sorted for execution"
    );
    for (got, want) in dag.nodes.iter().zip(expected.iter()) {
        assert_eq!(got.table, want.table);
        assert_eq!(got.record_id, want.record_id);
        assert_eq!(got.action, want.action);
        assert_eq!(got.depth, want.depth);
    }

    // Within depth 0 of the root: RemoveEdge → SetNull → CascadeDelete (root last among cascades).
    let depth0: Vec<_> = dag.nodes.iter().filter(|n| n.depth == 0).collect();
    let mut prev = 0u8;
    for w in depth0.iter().map(|n| n.action.wave_order()) {
        assert!(w >= prev, "wave order must be non-decreasing within depth");
        prev = w;
    }
    assert!(
        depth0
            .iter()
            .any(|n| matches!(n.action, DeletionAction::RemoveEdge { .. })),
        "expected RemoveEdge at depth 0"
    );
    assert!(
        depth0
            .iter()
            .any(|n| matches!(n.action, DeletionAction::SetNull { .. })),
        "expected SetNull at depth 0"
    );
    // Cascade child is deeper than root and must appear earlier in execution order.
    let child = dag
        .nodes
        .iter()
        .find(|n| n.table == "dn_child" && matches!(n.action, DeletionAction::CascadeDelete))
        .expect("cascade child node");
    let root = dag
        .nodes
        .iter()
        .find(|n| n.table == "dn_root" && matches!(n.action, DeletionAction::CascadeDelete))
        .expect("cascade root node");
    assert!(
        child.depth > root.depth,
        "child cascade depth {} must exceed root depth {}",
        child.depth,
        root.depth
    );
    let ci = dag
        .nodes
        .iter()
        .position(|n| std::ptr::eq(n, child))
        .unwrap();
    let ri = dag
        .nodes
        .iter()
        .position(|n| std::ptr::eq(n, root))
        .unwrap();
    assert!(
        ci < ri,
        "child CascadeDelete before root in execution order"
    );
}

#[tokio::test]
async fn delete_now_accepts_bare_and_matching_qualified_ids() {
    ensure_dn_schemas();
    let (v, backend) = mem_valence(Actor::User {
        user_id: "u1".into(),
    });
    backend
        .create_record("dn_id", json!({"id": "42"}))
        .await
        .unwrap();
    assert_eq!(normalize_record_id_for_deletion("dn_id", "dn_id:42"), "42");
    delete_entity_now("dn_id", "dn_id:42", &v)
        .await
        .expect("qualified id");
    assert!(QueryCore::get_stored_record_json("dn_id", "42", &v, DataUsePurpose::new(r"**Test:** Reloads fixture rows by id so the Valence suite can assert presence, absence, or field state after deletion and privacy scenarios. CI and developers running the suite only.", file!(), line!()))
        .await
        .unwrap()
        .is_none());

    backend
        .create_record("dn_id", json!({"id": "bare"}))
        .await
        .unwrap();
    delete_entity_now("dn_id", "bare", &v)
        .await
        .expect("bare id");
    assert!(QueryCore::get_stored_record_json("dn_id", "bare", &v, DataUsePurpose::new(r"**Test:** Reloads fixture rows by id so the Valence suite can assert presence, absence, or field state after deletion and privacy scenarios. CI and developers running the suite only.", file!(), line!()))
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn delete_now_preserves_colon_bearing_literal_primary_key() {
    ensure_dn_schemas();
    let literal = "permission_group:owners_xyz";
    assert_eq!(
        normalize_record_id_for_deletion("dn_pgp", literal),
        literal,
        "foreign table prefix must not be stripped"
    );

    let (v, backend) = mem_valence(Actor::User {
        user_id: "u1".into(),
    });
    backend
        .create_record("dn_pgp", json!({"id": literal, "role": "owner"}))
        .await
        .unwrap();

    delete_entity_now("dn_pgp", literal, &v)
        .await
        .expect("colon-bearing PK");
    assert!(QueryCore::get_stored_record_json("dn_pgp", literal, &v, DataUsePurpose::new(r"**Test:** Reloads fixture rows by id so the Valence suite can assert presence, absence, or field state after deletion and privacy scenarios. CI and developers running the suite only.", file!(), line!()))
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn delete_now_rejects_pending_queued_root() {
    ensure_dn_schemas();
    let (v, backend) = mem_valence(Actor::User {
        user_id: "u1".into(),
    });
    backend
        .create_record("dn_pending", json!({"id": "q1"}))
        .await
        .unwrap();
    OwnershipService::ensure_active_ownership("dn_pending", "q1", OwnerRef::system(), &v)
        .await
        .unwrap();
    OwnershipService::mark_pending_deletion("dn_pending", "q1", &v)
        .await
        .unwrap();

    let err = delete_entity_now("dn_pending", "q1", &v)
        .await
        .expect_err("pending root refused");
    assert!(matches!(err, Error::PendingDeletion(_)), "got {err:?}");
    assert!(QueryCore::get_stored_record_json("dn_pending", "q1", &v, DataUsePurpose::new(r"**Test:** Reloads fixture rows by id so the Valence suite can assert presence, absence, or field state after deletion and privacy scenarios. CI and developers running the suite only.", file!(), line!()))
        .await
        .unwrap()
        .is_some());
}

#[tokio::test]
async fn query_skips_rows_pending_deletion() {
    ensure_dn_schemas();
    let (v, backend) = mem_valence(Actor::User {
        user_id: "u1".into(),
    });
    for id in ["live", "queued"] {
        backend
            .create_record("dn_pending_q", json!({"id": id}))
            .await
            .unwrap();
        OwnershipService::ensure_active_ownership("dn_pending_q", id, OwnerRef::system(), &v)
            .await
            .unwrap();
    }
    OwnershipService::mark_pending_deletion("dn_pending_q", "queued", &v)
        .await
        .unwrap();

    let rows: Vec<serde_json::Value> = QueryCore::new("dn_pending_q".into())
        .execute(&v, DataUsePurpose::new(r"**Test:** Lists fixture rows so the Valence suite can check that a row queued for deletion drops out of query results, as it does from a get. CI and developers running the suite only.", file!(), line!()))
        .await
        .unwrap();
    // The schema declares no fields, so entity privacy returns each row as `{}`; the count
    // shows the queued row is gone.
    assert_eq!(rows.len(), 1, "rows: {rows:?}");

    OwnershipService::mark_pending_deletion("dn_pending_q", "live", &v)
        .await
        .unwrap();
    let rows: Vec<serde_json::Value> = QueryCore::new("dn_pending_q".into())
        .execute(&v, DataUsePurpose::new(r"**Test:** Lists fixture rows so the Valence suite can check that a row queued for deletion drops out of query results, as it does from a get. CI and developers running the suite only.", file!(), line!()))
        .await
        .unwrap();
    assert!(rows.is_empty(), "rows: {rows:?}");
}

#[tokio::test]
async fn delete_now_missing_row_returns_ok() {
    ensure_dn_schemas();
    let (v, _) = mem_valence(Actor::User {
        user_id: "u1".into(),
    });
    delete_entity_now("dn_missing", "no-such-row", &v)
        .await
        .expect("missing is Ok");
}

#[tokio::test]
async fn delete_now_dispatches_delete_side_effect_once() {
    ensure_dn_schemas();
    DN_SE_CALLS.store(0, Ordering::SeqCst);
    let (v, backend) = mem_valence(Actor::User {
        user_id: "u1".into(),
    });
    backend
        .create_record("dn_se", json!({"id": "s1"}))
        .await
        .unwrap();

    delete_entity_now("dn_se", "s1", &v)
        .await
        .expect("delete with SE");
    assert_eq!(DN_SE_CALLS.load(Ordering::SeqCst), 1);

    delete_entity_now("dn_se", "s1", &v)
        .await
        .expect("missing is Ok");
    assert_eq!(
        DN_SE_CALLS.load(Ordering::SeqCst),
        1,
        "missing row must not re-dispatch Delete side effects"
    );
}

#[tokio::test]
async fn delete_now_marks_ownership_deleted() {
    ensure_dn_schemas();
    let (v, backend) = mem_valence(Actor::User {
        user_id: "u1".into(),
    });
    backend
        .create_record("dn_own", json!({"id": "o1"}))
        .await
        .unwrap();
    OwnershipService::ensure_active_ownership("dn_own", "o1", OwnerRef::system(), &v)
        .await
        .unwrap();

    delete_entity_now("dn_own", "o1", &v).await.expect("delete");

    let own = OwnershipService::get_ownership_json("dn_own", "o1", &v)
        .await
        .unwrap()
        .expect("ownership row remains as audit");
    assert_eq!(own.get("status").and_then(|s| s.as_str()), Some("deleted"));
}

#[tokio::test]
async fn delete_now_invalidates_deleted_and_set_null_cache_entries() {
    ensure_dn_schemas();
    read_cache::clear_for_test();
    let (v, backend) = mem_valence(Actor::User {
        user_id: "u1".into(),
    });
    backend
        .create_record("dn_root", json!({"id": "cache1"}))
        .await
        .unwrap();
    backend
        .create_record(
            "dn_ref",
            json!({"id": "cache_r1", "parent_id": "dn_root:cache1", "name": "keep"}),
        )
        .await
        .unwrap();

    let be = v.active_backend().unwrap();
    let warm = read_cache::get_record_via_cache(&be, "dn_root", "cache1")
        .await
        .unwrap();
    assert!(warm.is_some());
    let warm_ref = read_cache::get_record_via_cache(&be, "dn_ref", "cache_r1")
        .await
        .unwrap();
    assert_eq!(
        warm_ref
            .as_ref()
            .and_then(|r| r.get("parent_id"))
            .and_then(|p| p.as_str()),
        Some("dn_root:cache1")
    );

    delete_entity_now("dn_root", "cache1", &v)
        .await
        .expect("cascade + setnull");

    assert!(read_cache::get_record_via_cache(&be, "dn_root", "cache1")
        .await
        .unwrap()
        .is_none());
    let after_ref = read_cache::get_record_via_cache(&be, "dn_ref", "cache_r1")
        .await
        .unwrap()
        .expect("set-null row remains");
    assert!(after_ref.get("parent_id").unwrap().is_null());
}

#[tokio::test]
async fn delete_now_partial_failure_then_idempotent_retry() {
    ensure_dn_schemas();
    DN_FAULT_SE_CALLS.store(0, Ordering::SeqCst);

    let inner: Arc<dyn DatabaseBackend> = Arc::new(InMemoryBackend::new());
    let fault_backend = Arc::new(FailNthDelete {
        inner: Arc::clone(&inner),
        deletes: AtomicUsize::new(0),
        fail_on: AtomicUsize::new(2),
    });
    let fault: Arc<dyn DatabaseBackend> = Arc::clone(&fault_backend) as _;
    let v = Valence::builder()
        .add_backend("default", Arc::clone(&fault))
        .with_actor(Actor::User {
            user_id: "u1".into(),
        })
        .build()
        .expect("build");

    fault
        .create_record("dn_fault_p", json!({"id": "fp1"}))
        .await
        .unwrap();
    fault
        .create_record(
            "dn_fault_c",
            json!({"id": "fc1", "parent_id": "dn_fault_p:fp1"}),
        )
        .await
        .unwrap();

    let err = delete_entity_now("dn_fault_p", "fp1", &v)
        .await
        .expect_err("second delete_record must fail");
    let msg = err.to_string();
    assert!(
        msg.contains("dn_fault_p:fp1") || msg.contains("injected delete failure"),
        "error should name safe table:id context, got {msg}"
    );
    assert_eq!(
        DN_FAULT_SE_CALLS.load(Ordering::SeqCst),
        0,
        "root SE must not run when root delete fails"
    );

    assert!(QueryCore::get_stored_record_json("dn_fault_c", "fc1", &v, DataUsePurpose::new(r"**Test:** Reloads fixture rows by id so the Valence suite can assert presence, absence, or field state after deletion and privacy scenarios. CI and developers running the suite only.", file!(), line!()))
        .await
        .unwrap()
        .is_none());
    assert!(QueryCore::get_stored_record_json("dn_fault_p", "fp1", &v, DataUsePurpose::new(r"**Test:** Reloads fixture rows by id so the Valence suite can assert presence, absence, or field state after deletion and privacy scenarios. CI and developers running the suite only.", file!(), line!()))
        .await
        .unwrap()
        .is_some());

    fault_backend.fail_on.store(0, Ordering::SeqCst);
    fault_backend.deletes.store(0, Ordering::SeqCst);

    delete_entity_now("dn_fault_p", "fp1", &v)
        .await
        .expect("idempotent retry completes");
    assert!(QueryCore::get_stored_record_json("dn_fault_p", "fp1", &v, DataUsePurpose::new(r"**Test:** Reloads fixture rows by id so the Valence suite can assert presence, absence, or field state after deletion and privacy scenarios. CI and developers running the suite only.", file!(), line!()))
        .await
        .unwrap()
        .is_none());
    assert_eq!(
        DN_FAULT_SE_CALLS.load(Ordering::SeqCst),
        1,
        "root Delete SE once after successful physical delete"
    );

    delete_entity_now("dn_fault_p", "fp1", &v)
        .await
        .expect("second retry on missing");
    assert_eq!(
        DN_FAULT_SE_CALLS.load(Ordering::SeqCst),
        1,
        "missing root must not re-fire SE"
    );
}

#[tokio::test]
async fn queued_delete_without_dispatcher_leaves_row_visible() {
    use valence_core::deletion::{
        is_deletion_dispatcher_registered, register_noop_deletion_dispatcher_for_tests,
    };
    use valence_core::queue_delete_entity_returning_run_id;

    ensure_dn_schemas();
    // No other test in this binary installs a dispatcher, so the process-global slot is empty
    // until the end of this test.
    assert!(!is_deletion_dispatcher_registered());
    let (v, backend) = mem_valence(Actor::User {
        user_id: "u1".into(),
    });
    backend
        .create_record("dn_pending_q", json!({"id": "nodisp"}))
        .await
        .unwrap();
    OwnershipService::ensure_active_ownership("dn_pending_q", "nodisp", OwnerRef::system(), &v)
        .await
        .unwrap();

    let err = queue_delete_entity_returning_run_id("dn_pending_q", "nodisp", &v)
        .await
        .expect_err("no dispatcher registered");
    assert!(matches!(err, Error::Internal(_)), "got {err:?}");
    assert!(
        QueryCore::get_stored_record_json("dn_pending_q", "nodisp", &v, DataUsePurpose::new(r"**Test:** Reloads a fixture row to check that a failed queued delete left it readable. CI and developers running the suite only.", file!(), line!()))
            .await
            .unwrap()
            .is_some(),
        "row must not be pending_deletion after a refused queued delete"
    );

    register_noop_deletion_dispatcher_for_tests();
    valence_core::deletion::register_deletion_run_schema_for_tests();
    let run_id = queue_delete_entity_returning_run_id("dn_pending_q", "nodisp", &v)
        .await
        .expect("queued delete with dispatcher");
    assert!(run_id.is_some());
}
