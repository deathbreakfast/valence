//! Persistence helpers for `valence_deletion_run` (host platform table).
//!
//! Every method acts as the caller's actor. The table's schema and privacy policies come from
//! the host platform crate that registers `valence_deletion_run`; reads drop the runs the
//! caller can't see, and writes are refused with [`Error::Privacy`] when no policy admits the
//! caller. Background jobs that need every run start as [`crate::actor::Actor::System`].

use chrono::Utc;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::admin_entity_delete::{DeletionRequestMeta, DELETION_DUE_DAYS};
use crate::data_use::DataUsePurpose;
use crate::error::{Error, Result};
use crate::privacy::{PrivacyEvaluator, PrivacyOperation};
use crate::query::{QueryCore, SortDirection, StringPredicate};
use crate::runtime::Valence;
use crate::schema::{SchemaMetadata, SchemaRegistry};

const RUN_TABLE: &str = "valence_deletion_run";

/// Run statuses that still have work left.
const ACTIVE_STATUSES: [&str; 3] = ["queued", "scanning", "processing"];

fn run_schema() -> Result<&'static SchemaMetadata> {
    SchemaRegistry::lookup(RUN_TABLE)
        .ok_or_else(|| Error::NotFound(format!("Schema not found: {RUN_TABLE}")))
}

pub struct DeletionService;

impl DeletionService {
    /// Insert a `queued` run for `root_table`/`root_record_id` and return its id.
    ///
    /// `actor_json` is stored as a string in `requested_by`. The run table's create policy
    /// decides who may insert it; the host platform's policy lets an actor create runs that
    /// name itself as the requester.
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`] when no `valence_deletion_run` schema is registered,
    /// [`Error::Privacy`] when the create policy refuses the caller, and backend errors.
    pub async fn create_run(
        root_table: &str,
        root_record_id: &str,
        actor_json: Value,
        v: &Valence,
    ) -> Result<String> {
        Self::create_run_with_request(
            root_table,
            root_record_id,
            actor_json,
            &DeletionRequestMeta::default(),
            v,
        )
        .await
    }

    /// Create a queued run that also records why it was asked for (`reason`, `ticket`) and
    /// `due_at`, [`DELETION_DUE_DAYS`] after `requested_at`. The due date is fixed here and
    /// never recomputed.
    ///
    /// # Errors
    ///
    /// Returns an error when the requested operation cannot be completed.
    pub async fn create_run_with_request(
        root_table: &str,
        root_record_id: &str,
        actor_json: Value,
        meta: &DeletionRequestMeta,
        v: &Valence,
    ) -> Result<String> {
        let run_id = Uuid::new_v4().to_string();
        let schema = run_schema()?;
        let requested_at = Utc::now();
        let due_at = requested_at + chrono::Duration::days(DELETION_DUE_DAYS);
        let row = json!({
            "id": run_id,
            "root_table": root_table,
            "root_record_id": root_record_id,
            "status": "queued",
            "total_steps": 0,
            "completed_steps": 0,
            "failed_steps": 0,
            "requested_by": actor_json.to_string(),
            "requested_at": requested_at,
            "due_at": due_at,
            "reason": meta.reason,
            "ticket": meta.ticket,
        });
        Self::create_record(
            schema,
            row,
            v,
            DataUsePurpose::new(
                r"When someone asks to **delete a record**, we **save a deletion run** naming the record, **who asked** and when, so the cascade can be tracked until every related row is gone. The requester and platform admins can follow the run's progress.",
                file!(),
                line!(),
            ),
        )
        .await?;
        Ok(run_id)
    }

    /// Load one run, or `None` when it is missing or the caller can't read it.
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`] when no `valence_deletion_run` schema is registered, and backend or
    /// policy evaluation errors.
    pub async fn get_run_json(run_id: &str, v: &Valence) -> Result<Option<Value>> {
        QueryCore::get_record_json(
            RUN_TABLE,
            run_id,
            v,
            DataUsePurpose::new(
                r"When someone opens a **deletion run**, or the deletion workers pick one up, we **load that run** with its status, step counts, **who asked** and why, to show its progress or decide the next step. Only the requester, platform admins and the deletion workers can load it.",
                file!(),
                line!(),
            ),
        )
        .await
    }

    /// Merge `patch` into a run the caller may update.
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`] for an unknown run (or a missing schema), [`Error::Privacy`] when
    /// the update policy refuses the caller, and backend errors.
    pub async fn merge_run(run_id: &str, patch: Value, v: &Valence) -> Result<()> {
        let schema = run_schema()?;
        let stored = QueryCore::get_stored_record_json(
            RUN_TABLE,
            run_id,
            v,
            DataUsePurpose::new(
                r"Before a **deletion run** is changed (its progress, a cancel or retry, or the reason and ticket an admin adds), we **load the stored run** to check the person or job changing it is allowed to. Nothing from this load is shown; it only decides whether the change goes ahead.",
                file!(),
                line!(),
            ),
        )
        .await?
        .ok_or_else(|| Error::NotFound(format!("deletion run {run_id}")))?;
        PrivacyEvaluator::check_entity_access(schema, PrivacyOperation::Update, &stored, v).await?;
        Self::merge_record(
            run_id,
            patch,
            v,
            DataUsePurpose::new(
                r"When a **deletion run** moves on (steps finish or fail, an admin cancels or retries it, or adds a reason and ticket), we **save those changes** on the run so its page shows where the deletion stands. The requester and platform admins see the result.",
                file!(),
                line!(),
            ),
        )
        .await
    }

    /// Runs for one root record that the caller can read, newest first (at most 50).
    ///
    /// # Errors
    ///
    /// Backend or policy evaluation errors.
    pub async fn list_runs_for_record(
        root_table: &str,
        root_record_id: &str,
        v: &Valence,
    ) -> Result<Vec<Value>> {
        QueryCore::new(RUN_TABLE.to_string())
            .where_string(
                "root_table".to_string(),
                StringPredicate::Equals(root_table.to_string()),
            )
            .where_string(
                "root_record_id".to_string(),
                StringPredicate::Equals(root_record_id.to_string()),
            )
            .order_by("requested_at".to_string(), SortDirection::Desc)
            .limit(50)
            .execute(
                v,
                DataUsePurpose::new(
                r"On a **record's page**, we **list the deletion runs** for that record, with their status and **who asked**, so you can see whether it is being deleted. You only see the runs you asked for, unless you are a platform admin.",
                file!(),
                line!(),
            ),
            )
            .await
    }

    /// Recent runs for one table (`root_table`) that the caller can read (at most 50).
    ///
    /// # Errors
    ///
    /// Backend or policy evaluation errors.
    pub async fn list_runs_for_schema(schema_table: &str, v: &Valence) -> Result<Vec<Value>> {
        QueryCore::new(RUN_TABLE.to_string())
            .where_string(
                "root_table".to_string(),
                StringPredicate::Equals(schema_table.to_string()),
            )
            .order_by("requested_at".to_string(), SortDirection::Desc)
            .limit(50)
            .execute(
                v,
                DataUsePurpose::new(
                r"On a **schema's page**, we **list recent deletion runs** for that table, with their status and **who asked**, as its deletion history. You only see the runs you asked for, unless you are a platform admin.",
                file!(),
                line!(),
            ),
            )
            .await
    }

    /// Count the caller-visible runs requested by `requested_by` (an actor JSON string) that
    /// are still `queued`, `scanning` or `processing`.
    ///
    /// Runs the caller can't read are not counted, so a member asking about anyone but
    /// themselves gets `0`.
    ///
    /// # Errors
    ///
    /// Backend or policy evaluation errors.
    pub async fn count_active_runs_for_requester(requested_by: &str, v: &Valence) -> Result<u64> {
        let rows: Vec<Value> = QueryCore::new(RUN_TABLE.to_string())
            .where_string(
                "requested_by".to_string(),
                StringPredicate::Equals(requested_by.to_string()),
            )
            .execute(
                v,
                DataUsePurpose::new(
                    r"On the **dashboard**, we **count your deletion runs that are still in progress** so the active deletions tile shows how many are waiting. Only the count is shown.",
                    file!(),
                    line!(),
                ),
            )
            .await?;
        let active = rows
            .iter()
            .filter(|row| {
                row.get("status")
                    .and_then(Value::as_str)
                    .is_some_and(|status| ACTIVE_STATUSES.contains(&status))
            })
            .count();
        Ok(u64::try_from(active).unwrap_or(u64::MAX))
    }

    /// Runs the caller can read, newest first (at most `limit`).
    ///
    /// # Errors
    ///
    /// Backend or policy evaluation errors.
    pub async fn list_runs_recent(limit: u32, v: &Valence) -> Result<Vec<Value>> {
        QueryCore::new(RUN_TABLE.to_string())
            .order_by("requested_at".to_string(), SortDirection::Desc)
            .limit(limit)
            .execute(
                v,
                DataUsePurpose::new(
                r"On the **deletion runs** page, we **list recent deletion runs** newest first, with their status, target record and **who asked**. Members see the runs they asked for; platform admins see every run.",
                file!(),
                line!(),
            ),
            )
            .await
    }

    /// Check the create policy for `row`, then insert it. `purpose` declares the call site's
    /// data use for the catalog; the backend write itself takes none.
    async fn create_record(
        schema: &'static SchemaMetadata,
        row: Value,
        v: &Valence,
        purpose: DataUsePurpose,
    ) -> Result<()> {
        let _ = purpose;
        PrivacyEvaluator::check_entity_access(schema, PrivacyOperation::Create, &row, v).await?;
        v.backend_for_table(RUN_TABLE)?
            .create_record(RUN_TABLE, row)
            .await
            .map_err(|e| Error::database(e.to_string()))
            .map(|_| ())
    }

    /// Merge `patch` into a run whose update the caller already passed. `purpose` declares the
    /// call site's data use for the catalog.
    async fn merge_record(
        run_id: &str,
        patch: Value,
        v: &Valence,
        purpose: DataUsePurpose,
    ) -> Result<()> {
        let _ = purpose;
        v.backend_for_table(RUN_TABLE)?
            .merge_record(RUN_TABLE, run_id, patch)
            .await
            .map_err(|e| Error::database(e.to_string()))
            .map(|_| ())
    }
}
