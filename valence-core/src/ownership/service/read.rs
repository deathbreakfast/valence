//! Ownership read paths: lookups, pending-deletion subsets, and owner rollups.

use std::collections::HashSet;
use std::sync::Arc;

use serde_json::Value;

use crate::data_use::DataUsePurpose;
use crate::error::{Error, Result};
use crate::query::{QueryCore, RecordPredicate, SortDirection};
use crate::runtime::Valence;
use crate::schema::SchemaRegistry;

use super::helpers::{
    normalize_pending_deletion_query_value, owner_id_query_values, ownership_colocate_enabled,
    ownership_row_id, parse_count_from_row, schema_skipped_for_owner_summary,
    skip_ownership_for_table, system_valence, OwnerDataSummary, OwnerSchemaRowCount,
    OWNER_SUMMARY_CONCURRENCY,
};
use super::OwnershipService;

/// Most ids in one pending-deletion lookup query: well under SQLite's expression depth
/// limit of 1000 and every backend's bind-parameter limit.
const PENDING_LOOKUP_CHUNK: usize = 256;

impl OwnershipService {
    /// Resolve the backend that stores `valence_data_ownership` rows for `valence_model`.
    /// # Errors
    ///
    /// Returns an error when the requested operation cannot be completed.
    pub(crate) fn ownership_backend(
        valence_model: &str,
        v: &Valence,
    ) -> Result<Arc<dyn crate::backend::DatabaseBackend>> {
        if ownership_colocate_enabled()
            && !skip_ownership_for_table(valence_model)
            && SchemaRegistry::global().has_schema(valence_model)
        {
            v.backend_for_table(valence_model)
        } else {
            v.backend_for_table("valence_data_ownership")
        }
    }

    /// Batched lookup; `None` when the ownership backend's engine has no compiled form.
    ///
    /// The SQL form has one `OR` term per id, and SQLite refuses expressions nested
    /// deeper than 1000, so ids go in chunks of [`PENDING_LOOKUP_CHUNK`].
    async fn pending_deletion_ids_via_in_query(
        valence_model: &str,
        bare_record_ids: &[String],
        v: &Valence,
    ) -> Result<Option<HashSet<String>>> {
        let sys = system_valence(v);
        let backend = Self::ownership_backend(valence_model, &sys)?;
        super::ensure_lookup_index_once(&backend).await;
        let mut pending = HashSet::new();
        for chunk in bare_record_ids.chunks(PENDING_LOOKUP_CHUNK) {
            let Some(compiled) = crate::compiled_query_factory::pending_deletion_record_ids(
                backend.engine_id(),
                valence_model,
                chunk,
            )?
            else {
                return Ok(None);
            };
            let rows = backend
                .execute_compiled_query(&compiled)
                .await
                .map_err(|e| Error::database(e.to_string()))?;
            pending.extend(rows.into_iter().filter_map(|row| {
                // SurrealQL `SELECT VALUE` yields the string; SQL yields `{ record_id }`.
                row.as_str()
                    .or_else(|| row.get("record_id").and_then(Value::as_str))
                    .map(normalize_pending_deletion_query_value)
            }));
        }
        Ok(Some(pending))
    }

    /// Bare ids of every `valence_model` row whose ownership status is `pending_deletion`.
    ///
    /// One query on the ownership table. `None` when the ownership backend's engine has no
    /// compiled form for it; callers then check rows one by one with
    /// [`Self::pending_deletion_bare_ids_subset`].
    /// # Errors
    ///
    /// Returns an error when the ownership backend can't be resolved or the query fails.
    pub async fn pending_deletion_bare_ids_for_model(
        valence_model: &str,
        v: &Valence,
    ) -> Result<Option<HashSet<String>>> {
        if skip_ownership_for_table(valence_model) {
            return Ok(Some(HashSet::new()));
        }
        let sys = system_valence(v);
        let backend = Self::ownership_backend(valence_model, &sys)?;
        super::ensure_lookup_index_once(&backend).await;
        let Some(compiled) = crate::compiled_query_factory::pending_deletion_record_ids_for_model(
            backend.engine_id(),
            valence_model,
        )?
        else {
            return Ok(None);
        };
        let rows = backend
            .execute_compiled_query(&compiled)
            .await
            .map_err(|e| Error::database(e.to_string()))?;
        Ok(Some(
            rows.into_iter()
                .filter_map(|row| {
                    row.as_str()
                        .or_else(|| row.get("record_id").and_then(Value::as_str))
                        .map(normalize_pending_deletion_query_value)
                })
                .collect(),
        ))
    }

    /// Load ownership JSON for a row, if present.
    /// # Errors
    ///
    /// Returns an error when the requested operation cannot be completed.
    pub async fn get_ownership_json(
        valence_model: &str,
        record_id: &str,
        v: &Valence,
    ) -> Result<Option<Value>> {
        let id = ownership_row_id(valence_model, record_id);
        let sys = system_valence(v);
        let backend = Self::ownership_backend(valence_model, &sys)?;
        backend
            .get_record("valence_data_ownership", &id)
            .await
            .map_err(|e| Error::database(e.to_string()))
    }

    /// Subset of `bare_record_ids` that currently have `status = pending_deletion` in ownership.
    /// # Errors
    ///
    /// Returns an error when the requested operation cannot be completed.
    pub async fn pending_deletion_bare_ids_subset(
        valence_model: &str,
        bare_record_ids: &[String],
        v: &Valence,
    ) -> Result<HashSet<String>> {
        if skip_ownership_for_table(valence_model) || bare_record_ids.is_empty() {
            return Ok(HashSet::new());
        }
        const POINT_LOOKUP_MAX: usize = 64;
        if ownership_colocate_enabled() || bare_record_ids.len() > POINT_LOOKUP_MAX {
            if let Some(ids) =
                Self::pending_deletion_ids_via_in_query(valence_model, bare_record_ids, v).await?
            {
                return Ok(ids);
            }
        }

        let sys = system_valence(v);
        let mut out = HashSet::with_capacity(bare_record_ids.len());
        let backend = Self::ownership_backend(valence_model, &sys)?;
        for bare_id in bare_record_ids {
            let id = ownership_row_id(valence_model, bare_id);
            let Some(json) = backend
                .get_record("valence_data_ownership", &id)
                .await
                .map_err(|e| Error::database(e.to_string()))?
            else {
                continue;
            };
            if json
                .get("status")
                .and_then(|s| s.as_str())
                .is_some_and(|s| s == "pending_deletion")
            {
                out.insert(bare_id.clone());
            }
        }
        Ok(out)
    }

    async fn count_ownership_rows_for_schema(
        valence_model: &str,
        owner_id: &str,
        owner_type: &str,
        status: &str,
        v: &Valence,
    ) -> Result<u64> {
        let sys = system_valence(v);
        let backend = Self::ownership_backend(valence_model, &sys)?;
        super::ensure_lookup_index_once(&backend).await;
        let owner_ids = owner_id_query_values(owner_id, owner_type);
        let compiled = crate::compiled_query_factory::count_ownership_rows_for_schema(
            backend.engine_id(),
            valence_model,
            &owner_ids,
            owner_type,
            status,
        )?;
        let rows = backend
            .execute_compiled_query(&compiled)
            .await
            .map_err(|e| Error::database(e.to_string()))?;
        Ok(rows.first().map_or(0, parse_count_from_row))
    }

    /// One page of `record_id`s `owner_id` / `owner_type` owns in `valence_model` with the given
    /// ownership `status` (`active` or `pending_deletion`), newest first.
    ///
    /// Orders by `created_at` then ownership row id, both descending. `created_at` is stamped
    /// by every [`OwnershipService::ensure_active_ownership`] call, and that call runs again
    /// when a record is re-saved, so this is most recently saved first, not first created.
    /// Rows written before `created_at` existed sort last until they are rewritten. On a table
    /// created before the column existed, the query fails with "no such column" until the next
    /// ownership write adds it, and the SQL backends report that as an empty list. `limit` and `offset` are clamped to
    /// [`MAX_QUERY_LIMIT`](crate::query::MAX_QUERY_LIMIT) and
    /// [`MAX_QUERY_OFFSET`](crate::query::MAX_QUERY_OFFSET).
    ///
    /// # Security
    ///
    /// Privileged: reads ownership rows under a system-scoped valence and applies no privacy
    /// policy, for any `owner_id`. Callers must pass the session actor's own owner id (as the
    /// Your data page does), never an id taken from a request, or a member could list another
    /// member's record ids. Authorize the caller before invoking.
    ///
    /// # Errors
    ///
    /// Returns an error when the backend has no compiled form for the query or the query fails.
    pub async fn list_owner_record_ids(
        owner_id: &str,
        owner_type: &str,
        valence_model: &str,
        status: &str,
        limit: u32,
        offset: u32,
        v: &Valence,
    ) -> Result<Vec<String>> {
        let sys = system_valence(v);
        let backend = Self::ownership_backend(valence_model, &sys)?;
        super::ensure_lookup_index_once(&backend).await;
        let owner_ids = owner_id_query_values(owner_id, owner_type);
        let compiled = crate::compiled_query_factory::list_ownership_record_ids_for_schema(
            backend.engine_id(),
            valence_model,
            &owner_ids,
            owner_type,
            status,
            limit,
            offset,
        )?;
        let rows = backend
            .execute_compiled_query(&compiled)
            .await
            .map_err(|e| Error::database(e.to_string()))?;
        Ok(rows
            .into_iter()
            .filter_map(|row| {
                // SurrealQL `SELECT VALUE` yields the string; SQL yields `{ record_id }`.
                row.as_str()
                    .or_else(|| row.get("record_id").and_then(Value::as_str))
                    .map(normalize_pending_deletion_query_value)
            })
            .collect())
    }

    /// Roll up ownership sidecar rows for `owner_id` / `owner_type` across registered schemas.
    /// # Errors
    ///
    /// Returns an error when the requested operation cannot be completed.
    pub async fn owner_data_summary(
        owner_id: &str,
        owner_type: &str,
        v: &Valence,
    ) -> Result<OwnerDataSummary> {
        let registry = SchemaRegistry::global();
        let schemas: Vec<&str> = registry
            .list_schemas()
            .into_iter()
            .filter(|table| {
                registry
                    .get_full_schema(table)
                    .is_some_and(|s| !schema_skipped_for_owner_summary(table, s))
            })
            .collect();

        let semaphore = Arc::new(tokio::sync::Semaphore::new(OWNER_SUMMARY_CONCURRENCY));
        let mut handles = Vec::with_capacity(schemas.len());

        for model in schemas {
            let owner_id = owner_id.to_string();
            let owner_type = owner_type.to_string();
            let v = v.clone();
            let permit = Arc::clone(&semaphore)
                .acquire_owned()
                .await
                .map_err(|e| Error::Internal(e.to_string()))?;
            handles.push(tokio::spawn(async move {
                let _permit = permit;
                let active = Self::count_ownership_rows_for_schema(
                    model,
                    &owner_id,
                    &owner_type,
                    "active",
                    &v,
                )
                .await?;
                let pending = Self::count_ownership_rows_for_schema(
                    model,
                    &owner_id,
                    &owner_type,
                    "pending_deletion",
                    &v,
                )
                .await?;
                Ok::<_, Error>(OwnerSchemaRowCount {
                    valence_model: model.to_string(),
                    active_rows: active,
                    pending_deletion_rows: pending,
                })
            }));
        }

        let mut rows_by_schema = Vec::new();
        for handle in handles {
            let row = handle.await.map_err(|e| Error::Internal(e.to_string()))??;
            if row.active_rows > 0 || row.pending_deletion_rows > 0 {
                rows_by_schema.push(row);
            }
        }

        rows_by_schema.sort_by(|a, b| {
            b.active_rows
                .cmp(&a.active_rows)
                .then_with(|| a.valence_model.cmp(&b.valence_model))
        });

        let owned_rows: u64 = rows_by_schema.iter().map(|r| r.active_rows).sum();
        let pending_deletion_rows: u64 =
            rows_by_schema.iter().map(|r| r.pending_deletion_rows).sum();
        let tables_with_data = rows_by_schema.iter().filter(|r| r.active_rows > 0).count() as u64;

        Ok(OwnerDataSummary {
            owned_rows,
            tables_with_data,
            pending_deletion_rows,
            rows_by_schema,
        })
    }

    /// Recent transfer rows for the ownership row of `valence_model` / `record_id`.
    /// # Errors
    ///
    /// Returns an error when the requested operation cannot be completed.
    pub async fn transfer_history(
        valence_model: &str,
        record_id: &str,
        v: &Valence,
        limit: u32,
    ) -> Result<Vec<Value>> {
        let oid = ownership_row_id(valence_model, record_id);
        let sys = system_valence(v);
        let q = QueryCore::new("valence_ownership_transfer".to_string())
            .select(vec!["*".to_string()])
            .where_record(
                "ownership_id".to_string(),
                RecordPredicate::Equals(crate::RecordId::new("valence_data_ownership", &oid)),
            )
            .order_by("transferred_at".to_string(), SortDirection::Desc)
            .limit(limit);
        let rows: Vec<Value> = q
            .execute(
                &sys,
                DataUsePurpose::new(
                    r"When operators review **ownership transfer history**, we **query those transfer rows** so the timeline of ownership changes for a record can be shown. Platform ownership tooling uses this listing.",
                    file!(),
                    line!(),
                ),
            )
            .await?;
        Ok(rows)
    }
}
