//! Privacy-checked model batches ([`ModelBatch`]) and the batch create hooks for codegen
//! `BatchCreatable` impls.

use std::future::Future;
use std::pin::Pin;

use async_trait::async_trait;
use serde::de::DeserializeOwned;
use serde::Serialize;

use crate::backend::WriteOp;
use crate::data_use::DataUsePurpose;
use crate::deletion::dag::{DeletionAction, DeletionDag, DeletionNode};
use crate::deletion::{
    apply_preauthorized_deletion_node, prepare_deletion, DeletionMode, PreparedDeletion,
};
use crate::error::{Error, Result};
use crate::model::Model;
use crate::query::QueryCore;
use crate::read_cache;
use crate::record_id::RecordId;
use crate::runtime::Valence;

/// Work a generated model queues to run once its row has committed.
type AfterCommit<'v> = Box<
    dyn FnOnce(serde_json::Value) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'v>>
        + Send
        + 'v,
>;

/// Several model writes applied all-or-nothing, each checked against its model's privacy
/// policies under the batch's actor.
///
/// Generated models add rows with `batch_create`, `batch_update` and `batch_update_if`, and
/// [`Self::delete_now`] queues a delete. Those run the same privacy, required-field and
/// unique-constraint checks as `Model::create`, `Model::update` and `Model::delete_now`
/// when the row is added, so a denied row fails before anything is written.
/// [`Self::require_at_least`] adds a guard that is checked inside the same transaction:
/// "only write this if at least N matching rows still exist".
/// [`Self::commit`] then applies every write through [`Valence::apply_batch`] and, once the
/// batch has committed, runs each row's ownership hook and side effects in order.
///
/// Limits:
///
/// - Every table must route to one backend that supports transactions (see
///   [`Valence::apply_batch`]).
/// - Unique constraints are checked against stored rows only, not between rows of the same
///   batch.
/// - Ownership and side effects run after commit, as they do for `Model::create`; a failure
///   there doesn't roll the batch back.
///
/// # Examples
///
/// ```rust,ignore
/// use valence::{use_, ModelBatch};
///
/// let mut batch = ModelBatch::new(&session_valence);
/// JournalLine::batch_create(debit, &mut batch, use_!(r#"..."#)).await?;
/// JournalLine::batch_create(credit, &mut batch, use_!(r#"..."#)).await?;
/// Account::batch_update(account.id_str(), account, &mut batch, use_!(r#"..."#)).await?;
/// batch.commit().await?;
/// ```
///
/// A guarded write: step down as a team lead only while another lead remains. Two leads
/// stepping down at once can't both pass, because the count and the delete commit
/// together.
///
/// ```rust,ignore
/// use valence::{use_, ModelBatch};
///
/// let mut batch = ModelBatch::new(&session_valence);
/// batch.require_at_least::<TeamMember>(
///     [("team", serde_json::json!(team_id)), ("seat", serde_json::json!("lead"))],
///     2,
/// );
/// batch.delete_now::<TeamMember>(&my_membership_id, use_!(r#"..."#)).await?;
/// match batch.commit().await {
///     Err(valence::Error::PreconditionFailed(_)) => { /* the last lead can't leave */ }
///     other => { other?; }
/// }
/// ```
pub struct ModelBatch<'v> {
    valence: &'v Valence,
    ops: Vec<WriteOp>,
    after: Vec<AfterCommit<'v>>,
    /// Deletion graph nodes that unlink many-to-many edges; applied after every row hook.
    edge_removals: Vec<DeletionNode>,
}

impl<'v> ModelBatch<'v> {
    /// Start an empty batch that writes as `valence`'s actor.
    #[must_use]
    pub fn new(valence: &'v Valence) -> Self {
        Self {
            valence,
            ops: Vec::new(),
            after: Vec::new(),
            edge_removals: Vec::new(),
        }
    }

    /// The handle (and so the actor) every row is checked and written under.
    #[must_use]
    pub fn valence(&self) -> &'v Valence {
        self.valence
    }

    /// Number of queued writes.
    #[must_use]
    pub fn len(&self) -> usize {
        self.ops.len()
    }

    /// Whether no writes are queued.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.ops.is_empty()
    }

    /// Queue an already-authorized write. Generated `batch_*` methods call this after their
    /// privacy checks; product code should use those instead.
    #[doc(hidden)]
    pub fn push_checked<F, Fut>(&mut self, op: WriteOp, after: F)
    where
        F: FnOnce(serde_json::Value) -> Fut + Send + 'v,
        Fut: Future<Output = Result<()>> + Send + 'v,
    {
        self.ops.push(op);
        self.after.push(Box::new(move |row| Box::pin(after(row))));
    }

    /// Queue a guard: the batch commits only if at least `at_least` rows of `M`'s table match
    /// every `(field, value)` pair in `filter` (`null` also matches a missing field).
    ///
    /// The count runs inside the batch's transaction at the guard's place in the queue, so
    /// put the guard before the writes it protects. Pass values in the shape the model
    /// stores them (`serde_json::to_value` of the field). The count covers stored rows
    /// whatever the actor may read; the only thing it reveals is whether the threshold held.
    ///
    /// On SQLite every batch holds the database write lock from its first op; on Postgres
    /// the guard locks the rows it counts until commit. Either way two batches guarding the
    /// same rows run one after the other, and the second counts what the first left.
    ///
    /// # Errors
    ///
    /// Nothing is checked until [`Self::commit`], which then returns
    /// [`Error::PreconditionFailed`] when too few rows match (and writes nothing), or
    /// [`Error::Validation`] on a SQL backend when a filter field isn't a column.
    pub fn require_at_least<M, I, S>(&mut self, filter: I, at_least: u64)
    where
        M: Model,
        I: IntoIterator<Item = (S, serde_json::Value)>,
        S: Into<String>,
    {
        let filter = filter.into_iter().map(|(f, v)| (f.into(), v)).collect();
        self.push_checked(
            WriteOp::RequireCount {
                table: M::table_name().to_string(),
                filter,
                at_least,
            },
            |_| async { Ok(()) },
        );
    }

    /// Check a delete like `Model::delete_now` does and queue it, with its deletion graph,
    /// on the batch.
    ///
    /// Delete privacy runs now under the batch's actor for the row and every row its
    /// connections cascade to, and `Restrict` connections are enforced. Cascaded deletes and
    /// `SetNull` clears join the batch, so they commit or roll back with it. After commit,
    /// each deleted row gets the same cache invalidation, ownership completion and Delete
    /// side effects as `Model::delete_now`, and then the graph's many-to-many edges are
    /// unlinked. Edge writes can't join a transaction, so that last step runs only once the
    /// batch has committed; if it fails, [`Self::commit`] returns the error with the rows
    /// already gone, and deleting again is not needed (orphaned edges point at no row).
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`] when the row is missing, [`Error::Privacy`] when a Delete policy
    /// denies any row of the graph, [`Error::Validation`] when a `Restrict` connection
    /// blocks the delete, and [`Error::PendingDeletion`] when a queued deletion already owns
    /// the row.
    pub async fn delete_now<M: Model>(&mut self, id: &str, purpose: DataUsePurpose) -> Result<()> {
        let _ = purpose;
        let valence = self.valence;
        let table = M::table_name();
        let mut dag = match prepare_deletion(table, id, DeletionMode::Now, valence).await? {
            PreparedDeletion::Ready { dag, .. } => dag,
            PreparedDeletion::Missing => {
                return Err(Error::NotFound(format!("{table}:{id}")));
            }
            PreparedDeletion::Pending { bare_id } => {
                return Err(Error::PendingDeletion(format!(
                    "{table}:{bare_id} is pending deletion"
                )));
            }
        };
        DeletionDag::sort_for_execution(&mut dag.nodes);
        for node in dag.nodes {
            if matches!(node.action, DeletionAction::RemoveEdge { .. }) {
                self.edge_removals.push(node);
                continue;
            }
            let Some(existing) = QueryCore::get_stored_record_json(
                &node.table,
                &node.record_id,
                valence,
                DataUsePurpose::new(
                    r"When a model **queues a delete in a batch**, we **load each row the deletion reaches** so its side effects can see the row as it was before the batch removes or clears it. The same request path building the batch uses this load.",
                    file!(),
                    line!(),
                ),
            )
            .await?
            else {
                continue;
            };
            let node_table = node.table;
            let record_id = node.record_id;
            match node.action {
                DeletionAction::CascadeDelete => self.push_checked(
                    WriteOp::Delete {
                        table: node_table.clone(),
                        id: record_id.clone(),
                    },
                    move |_| async move {
                        crate::deletion::after_cascade_delete(
                            &node_table,
                            &record_id,
                            existing,
                            valence,
                        )
                        .await;
                        Ok(())
                    },
                ),
                DeletionAction::SetNull { field } => self.push_checked(
                    WriteOp::Merge {
                        table: node_table.clone(),
                        id: record_id.clone(),
                        patch: serde_json::json!({ field: serde_json::Value::Null }),
                    },
                    move |_| async move {
                        read_cache::invalidate(&node_table, &record_id);
                        Ok(())
                    },
                ),
                DeletionAction::RemoveEdge { .. } => {
                    return Err(Error::Internal(
                        "ModelBatch::delete_now: edge removal reached the row arm".into(),
                    ));
                }
            }
        }
        Ok(())
    }

    /// Apply every queued write as one unit, then run each row's post-commit hooks.
    ///
    /// Returns the stored rows in the order they were added.
    ///
    /// # Errors
    ///
    /// Any error from [`Valence::apply_batch`], in which case none of the writes are visible:
    /// among them [`Error::PreconditionFailed`] when a [`Self::require_at_least`] guard no
    /// longer holds, and [`Error::Conflict`] when a `batch_update_if` guard changed. After a
    /// commit, the first error a post-commit hook (ownership, deserializing the row, or
    /// unlinking a deleted row's edges) returns.
    pub async fn commit(self) -> Result<Vec<serde_json::Value>> {
        let rows = self.valence.apply_batch(self.ops).await?;
        for (hook, row) in self.after.into_iter().zip(rows.iter().cloned()) {
            hook(row).await?;
        }
        for node in &self.edge_removals {
            apply_preauthorized_deletion_node(node, self.valence).await?;
        }
        Ok(rows)
    }
}

/// Marker trait for models participating in batch create codegen.
#[async_trait]
pub trait BatchCreatable: Serialize + DeserializeOwned + Send + 'static {
    fn table_name() -> &'static str;

    fn set_id(&mut self, id: RecordId);

    /// Checks a row before the host inserts it.
    ///
    /// The host's batch runtime must call this on every row it serializes. Generated
    /// models override it to refuse a row that leaves out a required field whose
    /// `read` policy can hide it, with the same `<table>.<field> is required`
    /// validation error `Model::create` returns.
    ///
    /// # Errors
    ///
    /// [`Error::Validation`](crate::error::Error::Validation) when a required field is
    /// missing or null.
    fn validate_batch_row(_row: &serde_json::Value) -> Result<()> {
        Ok(())
    }

    async fn ensure_ownership_after_batch_create(
        _created_row: serde_json::Value,
        _valence: &Valence,
    ) -> Result<()> {
        Ok(())
    }
}
