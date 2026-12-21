//! Shared helpers for compiling [`super::WhereClause::AnyOf`] in every dialect.

use super::WhereClause;
use crate::error::{Error, Result};

/// Reject groups an `AnyOf` can't hold: empty groups, and clauses whose rows are
/// post-filtered by privacy (connections and hops), which only work as top-level filters.
pub(super) fn check_group(group: &[WhereClause]) -> Result<()> {
    if group.is_empty() {
        return Err(Error::Validation(
            "where_any: every group needs at least one clause".into(),
        ));
    }
    for clause in group {
        match clause {
            WhereClause::Int(..)
            | WhereClause::String(..)
            | WhereClause::DateTime(..)
            | WhereClause::Record(..)
            | WhereClause::Null(..)
            | WhereClause::AnyOf(..) => {}
            _ => {
                return Err(Error::Validation(
                    "where_any: groups hold field predicates only, not connection or hop filters"
                        .into(),
                ));
            }
        }
    }
    Ok(())
}

/// AND-join one group's conditions, parenthesised when there is more than one.
pub(super) fn join_group(conditions: &[String]) -> String {
    if conditions.len() == 1 {
        conditions[0].clone()
    } else {
        format!("({})", conditions.join(" AND "))
    }
}

/// OR-join the groups as one parenthesised term; `none` (a false literal) when there are none.
pub(super) fn join_terms(terms: &[String], none: &str) -> String {
    match terms.len() {
        0 => none.to_string(),
        _ => format!("({})", terms.join(" OR ")),
    }
}
