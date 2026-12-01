//! Privacy policy port and schema-attached evaluators.

use crate::actor::Actor;
use crate::error::Result;
use crate::ports::actor::ActorContext;
use crate::privacy::row_filter::RowFilter;
use crate::privacy::types::{PrivacyOperation, PrivacyRule};
use crate::runtime::Valence;
use async_trait::async_trait;
use std::any::Any;

/// Per-rule evaluator referenced from schema metadata (not registered on the builder).
///
/// Attach consts in `valence_schema!` `policies:` blocks. See [`crate::privacy`].
///
/// An evaluator that needs a host port (a bot gate, say) reads it from the `&Valence` it is
/// given with [`Valence::extension`]; the host registers it per runtime with
/// [`crate::ValenceBuilder::extension`].
#[async_trait]
pub trait PolicyEvaluator: Send + Sync + std::fmt::Debug + Any + 'static {
    fn name(&self) -> &'static str;

    fn description(&self) -> Option<&'static str> {
        None
    }

    async fn evaluate(
        &self,
        _op: PrivacyOperation,
        _record: &serde_json::Value,
        _actor: &dyn ActorContext,
        _v: &Valence,
    ) -> Result<bool> {
        Ok(true)
    }

    /// This rule's Read check for `actor` restated as a [`RowFilter`], when it can be
    /// stated exactly over stored columns.
    ///
    /// Aggregates such as [`crate::query::QueryCore::sum_values`] push the table's Read
    /// policy down to SQL only when every rule in it returns `Some`; otherwise they load
    /// rows and call [`Self::evaluate`] on each. The default is `None`.
    ///
    /// An implementation must accept exactly the rows `evaluate(PrivacyOperation::Read, ..)`
    /// accepts for `actor`. A filter that admits more rows leaks them into totals.
    fn read_row_filter(&self, _actor: &Actor) -> Option<RowFilter> {
        None
    }

    fn as_any(&self) -> &dyn Any;
}

fn actor_from_context(actor: &dyn ActorContext) -> Result<Actor> {
    serde_json::from_value(actor.actor_json().clone())
        .map_err(|e| crate::error::Error::Internal(format!("invalid actor context: {e}")))
}

#[async_trait]
impl PolicyEvaluator for PrivacyRule {
    fn name(&self) -> &'static str {
        self.name
    }

    fn description(&self) -> Option<&'static str> {
        self.description
    }

    async fn evaluate(
        &self,
        _op: PrivacyOperation,
        record: &serde_json::Value,
        actor: &dyn ActorContext,
        _v: &Valence,
    ) -> Result<bool> {
        let viewer = actor_from_context(actor)?;
        Ok((self.check)(record, &viewer))
    }

    /// Known for the built-in rules in [`crate::privacy_policies`]; `None` for any other
    /// `check`.
    fn read_row_filter(&self, actor: &Actor) -> Option<RowFilter> {
        crate::privacy::policies::builtin_read_row_filter(self.check, actor)
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}
