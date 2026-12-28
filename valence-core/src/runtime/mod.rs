//! Valence runtime handle and builder.

mod builder;
mod edge_policy;
mod factory;

pub use builder::ValenceBuilder;
pub use factory::{RouterValenceFactory, RouterValenceFactoryConfig, ValenceFactory};

use crate::actor::Actor;
use crate::backend::DatabaseBackend;
use crate::error::{Error, Result};
use crate::owner_ref::OwnerRef;
use crate::ports::actor::ActorFactory;
use crate::ports::endpoints::DatabaseEndpointResolver;
use crate::ports::extensions::PortExtensions;
use crate::ports::secrets::SecretProvider;
use crate::record_id::RecordId;
use crate::request_cache::RequestPermissionCache;
use crate::router::DatabaseRouter;
use crate::router_key::router_key;
use crate::schema::SchemaRegistry;
use std::sync::Arc;
use valence_telemetry::TelemetrySink;

/// Host-assembled Valence handle.
#[derive(Clone)]
pub struct Valence {
    pub(crate) router: Arc<DatabaseRouter>,
    pub(crate) active_backend_key: String,
    telemetry_sink: Arc<dyn TelemetrySink>,
    secret_provider: Arc<dyn SecretProvider>,
    actor_factory: Arc<dyn ActorFactory>,
    endpoint_resolver: Arc<dyn DatabaseEndpointResolver>,
    port_extensions: PortExtensions,
    actor: Actor,
    owner_override: Option<OwnerRef>,
    permission_cache: Option<RequestPermissionCache>,
}

impl Valence {
    pub fn builder() -> ValenceBuilder {
        ValenceBuilder::new()
    }

    pub fn database_router(&self) -> &Arc<DatabaseRouter> {
        &self.router
    }

    /// # Errors
    ///
    /// Returns an error when the requested operation cannot be completed.
    pub fn active_backend(&self) -> Result<Arc<dyn DatabaseBackend>> {
        self.router.resolve(&self.active_backend_key)
    }

    /// # Errors
    ///
    /// Returns an error when the requested operation cannot be completed.
    pub fn backend_for_table(&self, table: &str) -> Result<Arc<dyn DatabaseBackend>> {
        let Some(meta) = SchemaRegistry::global().get_schema(table) else {
            return self.active_backend();
        };
        let eval = meta.schema.database_evaluator;
        let key = router_key(eval.logical_name(), eval.engine_id());
        self.router
            .resolve(&key)
            .or_else(|_| self.active_backend())
            .inspect_err(|_e| {
                crate::instrumentation::metrics::record_router_resolve_error(table);
            })
    }

    /// Apply several writes atomically on the backend that owns their tables.
    ///
    /// Raw backend-level batch: it does not run model privacy policies, ownership hooks or
    /// side effects, so use it for rows the caller is already allowed to write.
    /// Every table must route to the same backend, and that backend must report
    /// [`crate::BackendCapabilities::supports_transactions`].
    ///
    /// # Errors
    ///
    /// Returns [`Error::Validation`] when the ops span more than one backend or the backend
    /// has no transaction support, and any error the backend raises while applying the batch
    /// (in which case none of the writes are visible).
    pub async fn apply_batch(&self, ops: Vec<crate::WriteOp>) -> Result<Vec<serde_json::Value>> {
        let Some(first) = ops.first() else {
            return Ok(Vec::new());
        };
        let backend = self.backend_for_table(first.table())?;
        for op in &ops[1..] {
            if !Arc::ptr_eq(&backend, &self.backend_for_table(op.table())?) {
                return Err(Error::Validation(
                    "cross-backend transactions are not supported: batch tables route to different backends"
                        .into(),
                ));
            }
        }
        if !backend.capabilities().supports_transactions {
            return Err(Error::Validation(format!(
                "backend {} does not support transactions",
                backend.engine_id()
            )));
        }
        backend.apply_batch(ops).await
    }

    pub fn telemetry_sink(&self) -> &Arc<dyn TelemetrySink> {
        &self.telemetry_sink
    }

    pub fn secret_provider(&self) -> &Arc<dyn SecretProvider> {
        &self.secret_provider
    }

    pub fn actor_factory(&self) -> &Arc<dyn ActorFactory> {
        &self.actor_factory
    }

    pub fn endpoint_resolver(&self) -> &Arc<dyn DatabaseEndpointResolver> {
        &self.endpoint_resolver
    }

    /// Host port registered with [`ValenceBuilder::extension`], if any.
    ///
    /// Handles made with [`Self::with_actor`] and [`Self::with_owner_override`] share the
    /// same ports. Meant for [`crate::PolicyEvaluator::evaluate`], which receives this handle.
    pub fn extension<T: Send + Sync + 'static>(&self) -> Option<Arc<T>> {
        self.port_extensions.get::<T>()
    }

    pub fn actor(&self) -> &Actor {
        &self.actor
    }

    /// Clone this handle with a different actor.
    ///
    /// # Security
    ///
    /// Privileged: hosts must not expose raw `with_actor(Actor::System)` (or other elevated
    /// actors) from untrusted client input. Bind actors from session/JWT at the host edge.
    #[must_use]
    pub fn with_actor(&self, actor: Actor) -> Self {
        Self {
            actor,
            ..self.clone()
        }
    }

    /// Clone this handle with an ownership override.
    ///
    /// # Security
    ///
    /// Privileged: do not accept client-supplied owner overrides without host authorization.
    #[must_use]
    pub fn with_owner_override(&self, owner: OwnerRef) -> Self {
        Self {
            owner_override: Some(owner),
            ..self.clone()
        }
    }

    pub fn owner_override(&self) -> Option<&OwnerRef> {
        self.owner_override.as_ref()
    }

    /// Request-scoped permission check cache, when enabled on the builder.
    pub fn permission_cache(&self) -> Option<&RequestPermissionCache> {
        self.permission_cache.as_ref()
    }

    /// Navigate ManyToMany edges and return target [`RecordId`] values.
    ///
    /// # Security
    ///
    /// Raw edge read — no schema privacy. Do not expose as a client API without host authz.
    ///
    /// # Errors
    ///
    /// Returns an error when the requested operation cannot be completed.
    pub async fn get_many_to_many_target_record_ids(
        &self,
        from: &RecordId,
        edge_table: &str,
        purpose: crate::data_use::DataUsePurpose,
    ) -> Result<Vec<RecordId>> {
        let _ = purpose;
        let backend = self.active_backend()?;
        backend.get_edge_targets(from, edge_table).await
    }

    /// Navigate ManyToMany edges for many sources in one backend call.
    ///
    /// Returns one target list per entry of `from`, in the same order. SQLite, Postgres and
    /// the in-memory backend read every source in one round trip per table (chunked);
    /// other backends read them one by one.
    ///
    /// # Security
    ///
    /// Raw edge read, like [`Self::get_many_to_many_target_record_ids`]: no schema privacy.
    /// Prefer the generated `Model::<connection>_target_ids_for`, which only takes rows the
    /// caller has already read.
    ///
    /// # Errors
    ///
    /// Returns an error when the requested operation cannot be completed.
    pub async fn get_many_to_many_target_record_ids_many(
        &self,
        from: &[RecordId],
        edge_table: &str,
        purpose: crate::data_use::DataUsePurpose,
    ) -> Result<Vec<Vec<RecordId>>> {
        let _ = purpose;
        if from.is_empty() {
            return Ok(Vec::new());
        }
        let backend = self.active_backend()?;
        backend.get_edge_targets_many(from, edge_table).await
    }

    /// Create a graph edge between two records in `edge_table`.
    ///
    /// # Security
    ///
    /// The check depends on the ManyToMany connection on `from`'s schema whose `edge_table`
    /// matches:
    ///
    /// - With `edge_policy: SourceUpdateTargetRead`, Valence loads both stored rows and
    ///   refuses the write unless the actor passes the source schema's Update policy on
    ///   `from` and the target schema's Read policy on `to`. Bypasses come only from those
    ///   policies (for example `always_allow: [SYSTEM_ONLY]`).
    /// - Without it, this is a raw edge write with no schema privacy, and hosts must
    ///   authorize before calling. The generated `relate_to_*` methods always check the stored
    ///   source row's Update policy first; prefer them.
    ///
    /// # Errors
    ///
    /// On a checked edge: [`crate::Error::NotFound`] when either row (or its table) is
    /// missing, [`crate::Error::Privacy`] when a policy denies, and nothing is written.
    /// Otherwise any backend error.
    pub async fn relate_edge(
        &self,
        edge_table: &str,
        from: &RecordId,
        to: &RecordId,
        purpose: crate::data_use::DataUsePurpose,
    ) -> Result<()> {
        edge_policy::check_edge_write(self, edge_table, from, to, purpose).await?;
        let backend = self.active_backend()?;
        backend.relate_edge(from, edge_table, to).await
    }

    /// Delete a graph edge between two records in `edge_table`.
    ///
    /// # Security
    ///
    /// Checked the same way as [`Self::relate_edge`]: an edge whose connection sets
    /// `edge_policy: SourceUpdateTargetRead` needs Update on `from` and Read on `to`, so an
    /// actor who can only read the source can't strip its links. Without the attribute this
    /// is a raw edge delete, and hosts must authorize before calling. The generated
    /// `unrelate_from_*` methods always check the stored source row's Update policy first.
    ///
    /// # Errors
    ///
    /// On a checked edge: [`crate::Error::NotFound`] when either row (or its table) is
    /// missing, [`crate::Error::Privacy`] when a policy denies, and nothing is removed.
    /// Otherwise any backend error.
    pub async fn unrelate_edge(
        &self,
        edge_table: &str,
        from: &RecordId,
        to: &RecordId,
        purpose: crate::data_use::DataUsePurpose,
    ) -> Result<()> {
        edge_policy::check_edge_write(self, edge_table, from, to, purpose).await?;
        self.unrelate_edge_unchecked(edge_table, from, to).await
    }

    /// Raw edge delete for the deletion engine, which has already checked Delete on the
    /// root row and must remove links whose endpoint row may already be gone.
    pub(crate) async fn unrelate_edge_unchecked(
        &self,
        edge_table: &str,
        from: &RecordId,
        to: &RecordId,
    ) -> Result<()> {
        let backend = self.active_backend()?;
        backend.unrelate_edge(from, edge_table, to).await
    }

    /// # Errors
    ///
    /// Returns an error when the requested operation cannot be completed.
    pub async fn ensure_unique_field_index(&self, table: &str, field: &str) -> Result<()> {
        let backend = self.backend_for_table(table)?;
        backend.define_unique_index(table, field).await
    }

    /// Apply native TTL (or warn once) for every schema that declares `ttl:`.
    ///
    /// Primary host wire-up after backends are registered. Scrapes
    /// [`crate::SchemaRegistry`] (inventory / `auto_discover`) — no hand list of tables.
    ///
    /// # Errors
    ///
    /// See [`crate::ttl::ensure_ttl_for_all`].
    pub async fn ensure_ttl_for_all(&self) -> Result<()> {
        crate::ttl::ensure_ttl_for_all(self).await
    }

    /// Apply native TTL for `table`, or warn once when the backend is Deferred/Unsupported.
    ///
    /// Prefer [`Self::ensure_ttl_for_all`] at boot; use this for incremental/single-table cases.
    ///
    /// # Errors
    ///
    /// See [`crate::ttl::ensure_ttl_for_table`].
    pub async fn ensure_ttl_for_table(&self, table: &str) -> Result<()> {
        crate::ttl::ensure_ttl_for_table(self, table).await
    }

    /// Create typed physical tables for every schema in [`crate::SchemaRegistry`].
    ///
    /// # Errors
    ///
    /// See [`crate::storage_layout::ensure_typed_tables_from_registry`].
    pub async fn ensure_typed_tables_from_registry(&self) -> Result<()> {
        crate::storage_layout::ensure_typed_tables_from_registry(self).await
    }

    /// Additive-sync typed tables for every schema in [`crate::SchemaRegistry`].
    ///
    /// # Errors
    ///
    /// See [`crate::storage_layout::sync_typed_tables_from_registry`].
    pub async fn sync_typed_tables_from_registry(&self) -> Result<()> {
        crate::storage_layout::sync_typed_tables_from_registry(self).await
    }

    pub fn is_system(&self) -> bool {
        self.actor.is_system()
    }
}

impl std::fmt::Debug for Valence {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Valence")
            .field("active_backend_key", &self.active_backend_key)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ports::actor::JsonActorFactory;

    #[test]
    fn builder_requires_backend() {
        let err = Valence::builder()
            .actor_factory(Arc::new(JsonActorFactory))
            .build()
            .unwrap_err();
        assert!(err.to_string().contains("at least one backend"));
    }

    #[test]
    fn builder_accepts_actor_with_backend() {
        use crate::backend::DatabaseBackend;
        use async_trait::async_trait;
        use std::sync::atomic::{AtomicUsize, Ordering};

        #[derive(Debug)]
        struct MockBackend;

        #[async_trait]
        impl DatabaseBackend for MockBackend {
            fn engine_id(&self) -> &'static str {
                "mem"
            }

            fn capabilities(&self) -> crate::backend::BackendCapabilities {
                crate::backend::BackendCapabilities::mem()
            }

            async fn execute_compiled_query(
                &self,
                _compiled: &crate::compiled_query::CompiledQuery,
            ) -> crate::error::Result<Vec<serde_json::Value>> {
                Ok(vec![])
            }

            async fn get_record(
                &self,
                _table: &str,
                _id: &str,
            ) -> crate::error::Result<Option<serde_json::Value>> {
                static GETS: AtomicUsize = AtomicUsize::new(0);
                GETS.fetch_add(1, Ordering::SeqCst);
                Ok(None)
            }

            async fn create_record(
                &self,
                _table: &str,
                _content: serde_json::Value,
            ) -> crate::error::Result<serde_json::Value> {
                Ok(serde_json::json!({}))
            }

            async fn update_record(
                &self,
                _table: &str,
                _id: &str,
                _content: serde_json::Value,
            ) -> crate::error::Result<serde_json::Value> {
                Ok(serde_json::json!({}))
            }

            async fn upsert_record(
                &self,
                _table: &str,
                _id: &str,
                _content: serde_json::Value,
            ) -> crate::error::Result<serde_json::Value> {
                Ok(serde_json::json!({}))
            }

            async fn delete_record(&self, _table: &str, _id: &str) -> crate::error::Result<()> {
                Ok(())
            }

            async fn relate_edge(
                &self,
                _from: &crate::record_id::RecordId,
                _edge_table: &str,
                _to: &crate::record_id::RecordId,
            ) -> crate::error::Result<()> {
                Ok(())
            }

            async fn unrelate_edge(
                &self,
                _from: &crate::record_id::RecordId,
                _edge_table: &str,
                _to: &crate::record_id::RecordId,
            ) -> crate::error::Result<()> {
                Ok(())
            }

            async fn get_edge_targets(
                &self,
                _from: &crate::record_id::RecordId,
                _edge_table: &str,
            ) -> crate::error::Result<Vec<crate::record_id::RecordId>> {
                Ok(vec![])
            }
        }

        let v = Valence::builder()
            .add_backend("default", Arc::new(MockBackend))
            .with_actor(Actor::System {
                operation: "test".into(),
            })
            .build()
            .expect("build");
        assert!(v.is_system());
        let _ = v.active_backend().expect("backend");
    }
}
