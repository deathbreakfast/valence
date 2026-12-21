//! [`RowFilter`]: a Read policy restated as a predicate over stored columns.

use crate::actor::Actor;

/// A Read rule, or a whole Read policy, restated for one actor as a predicate over a
/// row's stored columns.
///
/// [`crate::query::QueryCore::sum_values`] and [`crate::query::QueryCore::count_values`]
/// use it to aggregate in SQL instead of loading every row and checking it in Rust. A
/// filter must match exactly the rows the rule it came from accepts: a filter that admits
/// more rows leaks them into totals. See [`crate::PolicyEvaluator::read_row_filter`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum RowFilter {
    /// Every row matches.
    True,
    /// No row matches.
    False,
    /// The row's `field` names `user_id`, compared the way
    /// [`check_owner_by_field`](crate::privacy_policies::owner::check_owner_by_field)
    /// compares them: a stored value holding `:` counts as the text between its first and
    /// second `:`. `user_id` is already normalized and never contains `:`. A null field
    /// never matches.
    OwnedBy {
        /// Column holding the owner id.
        field: String,
        /// Normalized user id of the viewer.
        user_id: String,
    },
    /// Rows the inner filter rejects.
    Not(Box<RowFilter>),
    /// Rows every inner filter accepts.
    And(Vec<RowFilter>),
    /// Rows any inner filter accepts.
    Or(Vec<RowFilter>),
}

impl RowFilter {
    /// Filter for an owner rule keyed on `field`, as seen by `viewer`.
    ///
    /// [`Actor::System`] owns every row and an actor without a user id owns none, matching
    /// [`check_owner_by_field`](crate::privacy_policies::owner::check_owner_by_field).
    #[must_use]
    pub fn owned_by(field: &str, viewer: &Actor) -> Self {
        if viewer.is_system() {
            return Self::True;
        }
        let Some(viewer_id) = viewer.user_id() else {
            return Self::False;
        };
        let user_id = viewer_id.split(':').nth(1).unwrap_or(viewer_id);
        Self::OwnedBy {
            field: field.to_string(),
            user_id: user_id.to_string(),
        }
    }

    /// Rows any of `filters` accepts; [`Self::False`] when there are none.
    #[must_use]
    pub fn any(filters: impl IntoIterator<Item = Self>) -> Self {
        let mut kept = Vec::new();
        for filter in filters {
            match filter {
                Self::True => return Self::True,
                Self::False => {}
                other => kept.push(other),
            }
        }
        match kept.len() {
            0 => Self::False,
            1 => kept.pop().unwrap_or(Self::False),
            _ => Self::Or(kept),
        }
    }

    /// Rows every one of `filters` accepts; [`Self::True`] when there are none.
    #[must_use]
    pub fn all(filters: impl IntoIterator<Item = Self>) -> Self {
        let mut kept = Vec::new();
        for filter in filters {
            match filter {
                Self::False => return Self::False,
                Self::True => {}
                other => kept.push(other),
            }
        }
        match kept.len() {
            0 => Self::True,
            1 => kept.pop().unwrap_or(Self::True),
            _ => Self::And(kept),
        }
    }

    /// Rows this filter rejects.
    #[must_use]
    pub fn negate(self) -> Self {
        match self {
            Self::True => Self::False,
            Self::False => Self::True,
            Self::Not(inner) => *inner,
            other => Self::Not(Box::new(other)),
        }
    }

    /// A Read policy's rule buckets, each rule already a filter, composed the way
    /// [`crate::privacy::PrivacyEvaluator`] runs them: a matching `always_block` rule
    /// denies, then a matching `always_allow` rule allows, then `block` denies, then
    /// `allow` allows, and nothing else reads. With no rules at all only
    /// [`Actor::System`] reads.
    #[must_use]
    pub fn from_read_buckets(
        always_block: Vec<Self>,
        always_allow: Vec<Self>,
        block: Vec<Self>,
        allow: Vec<Self>,
        viewer: &Actor,
    ) -> Self {
        if always_block.is_empty()
            && always_allow.is_empty()
            && block.is_empty()
            && allow.is_empty()
        {
            return if viewer.is_system() {
                Self::True
            } else {
                Self::False
            };
        }
        Self::all([
            Self::any(always_block).negate(),
            Self::any([
                Self::any(always_allow),
                Self::all([Self::any(block).negate(), Self::any(allow)]),
            ]),
        ])
    }

    /// Every column an [`Self::OwnedBy`] leaf reads.
    #[must_use]
    pub fn owner_fields(&self) -> Vec<&str> {
        let mut out = Vec::new();
        self.collect_owner_fields(&mut out);
        out
    }

    fn collect_owner_fields<'a>(&'a self, out: &mut Vec<&'a str>) {
        match self {
            Self::True | Self::False => {}
            Self::OwnedBy { field, .. } => out.push(field),
            Self::Not(inner) => inner.collect_owner_fields(out),
            Self::And(parts) | Self::Or(parts) => {
                for part in parts {
                    part.collect_owner_fields(out);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::RowFilter;
    use crate::actor::Actor;
    use crate::privacy::{PolicyEvaluator, PrivacyEvaluator, PrivacyPolicy, PrivacyRule};
    use crate::privacy_policies::{common, owner};
    use serde_json::{json, Value};

    /// The SQLite owner expression, in Rust: compare the stored text after its first `:`.
    fn stored_owner_matches(stored: Option<&str>, user_id: &str) -> bool {
        let Some(stored) = stored else {
            return false;
        };
        match stored.find(':') {
            None => stored == user_id,
            Some(i) => {
                let tail = &stored[i + 1..];
                tail == user_id || tail.starts_with(&format!("{user_id}:"))
            }
        }
    }

    /// `filter` against a row's stored columns (`id` is the bare id).
    fn interpret(filter: &RowFilter, columns: &Value) -> bool {
        match filter {
            RowFilter::True => true,
            RowFilter::False => false,
            RowFilter::OwnedBy { field, user_id } => {
                stored_owner_matches(columns.get(field).and_then(Value::as_str), user_id)
            }
            RowFilter::Not(inner) => !interpret(inner, columns),
            RowFilter::And(parts) => parts.iter().all(|p| interpret(p, columns)),
            RowFilter::Or(parts) => parts.iter().any(|p| interpret(p, columns)),
        }
    }

    fn filters(rules: &[PrivacyRule], viewer: &Actor) -> Vec<RowFilter> {
        rules
            .iter()
            .map(|r| {
                r.read_row_filter(viewer)
                    .expect("built-in rule has a row filter")
            })
            .collect()
    }

    #[test]
    fn builtin_rules_have_row_filters_and_custom_rules_do_not() {
        let alice = Actor::User {
            user_id: "alice".into(),
        };
        assert_eq!(
            common::PUBLIC_READ.read_row_filter(&alice),
            Some(RowFilter::True)
        );
        assert_eq!(
            common::BLOCK_ALL.read_row_filter(&alice),
            Some(RowFilter::True)
        );
        assert_eq!(
            common::AUTHENTICATED.read_row_filter(&alice),
            Some(RowFilter::True)
        );
        assert_eq!(
            common::AUTHENTICATED.read_row_filter(&Actor::Anonymous),
            Some(RowFilter::False)
        );
        assert_eq!(
            common::SYSTEM_ONLY.read_row_filter(&alice),
            Some(RowFilter::False)
        );
        assert_eq!(
            owner::OWNER_BY_USER_FIELD.read_row_filter(&alice),
            Some(RowFilter::owned_by("user", &alice))
        );
        assert_eq!(
            owner::owner_by_id().read_row_filter(&alice),
            Some(RowFilter::owned_by("id", &alice))
        );
        let custom = PrivacyRule {
            name: "custom",
            description: None,
            check: |record, _| record.get("public").is_some(),
        };
        assert_eq!(custom.read_row_filter(&alice), None);
    }

    /// Every policy of up to one built-in rule per bucket, for every actor and a spread of
    /// stored owner values, gives the same answer as `PrivacyEvaluator::evaluate`.
    #[test]
    fn composed_filter_matches_the_evaluator() {
        let rules = [
            None,
            Some(common::PUBLIC_READ),
            Some(common::AUTHENTICATED),
            Some(common::SYSTEM_ONLY),
            Some(common::BLOCK_ALL),
            Some(owner::OWNER_BY_USER_FIELD),
            Some(owner::OWNER_BY_ID),
        ];
        let actors = [
            Actor::User {
                user_id: "alice".into(),
            },
            Actor::User {
                user_id: "user:alice".into(),
            },
            Actor::User {
                user_id: "bob".into(),
            },
            Actor::System {
                operation: "job".into(),
            },
            Actor::ServiceUser {
                service_name: "svc:ingest".into(),
            },
            Actor::Anonymous,
        ];
        let owners = [
            json!("alice"),
            json!("user:alice"),
            json!("t:alice:x"),
            json!("t:alicex"),
            json!(":alice"),
            json!("t:"),
            json!(""),
            json!("bob"),
            Value::Null,
        ];
        let ids = ["alice", "x:alice", "bob"];
        let one = |r: &Option<PrivacyRule>| r.iter().cloned().collect::<Vec<_>>();
        let mut checked = 0;
        for ab in &rules {
            for aa in &rules {
                for b in &rules {
                    for al in &rules {
                        let policy = PrivacyPolicy {
                            always_block: one(ab),
                            always_allow: one(aa),
                            block: one(b),
                            allow: one(al),
                        };
                        for viewer in &actors {
                            let filter = RowFilter::from_read_buckets(
                                filters(&policy.always_block, viewer),
                                filters(&policy.always_allow, viewer),
                                filters(&policy.block, viewer),
                                filters(&policy.allow, viewer),
                                viewer,
                            );
                            for owner in &owners {
                                for id in ids {
                                    let row = json!({
                                        "id": {"table": "t", "id": id},
                                        "user": owner,
                                    });
                                    let columns = json!({"id": id, "user": owner});
                                    assert_eq!(
                                        interpret(&filter, &columns),
                                        PrivacyEvaluator::evaluate(&policy, &row, viewer).is_ok(),
                                        "policy {policy:?} viewer {viewer:?} row {row}"
                                    );
                                    checked += 1;
                                }
                            }
                        }
                    }
                }
            }
        }
        assert!(checked > 100_000);
    }

    fn owned(field: &str, user: &str) -> RowFilter {
        RowFilter::OwnedBy {
            field: field.into(),
            user_id: user.into(),
        }
    }

    #[test]
    fn owned_by_resolves_per_actor() {
        let system = Actor::System {
            operation: "job".into(),
        };
        let bot = Actor::ServiceUser {
            service_name: "svc:ingest".into(),
        };
        assert_eq!(RowFilter::owned_by("user", &system), RowFilter::True);
        assert_eq!(RowFilter::owned_by("user", &bot), RowFilter::False);
        assert_eq!(
            RowFilter::owned_by("user", &Actor::Anonymous),
            RowFilter::False
        );
        let alice = Actor::User {
            user_id: "alice".into(),
        };
        assert_eq!(RowFilter::owned_by("user", &alice), owned("user", "alice"));
        let prefixed = Actor::User {
            user_id: "user:alice:x".into(),
        };
        assert_eq!(
            RowFilter::owned_by("user", &prefixed),
            owned("user", "alice")
        );
    }

    #[test]
    fn combinators_fold_constants() {
        assert_eq!(RowFilter::any([]), RowFilter::False);
        assert_eq!(RowFilter::all([]), RowFilter::True);
        assert_eq!(
            RowFilter::any([RowFilter::False, owned("u", "a"), RowFilter::True]),
            RowFilter::True
        );
        assert_eq!(
            RowFilter::all([RowFilter::True, owned("u", "a")]),
            owned("u", "a")
        );
        assert_eq!(
            RowFilter::all([owned("u", "a"), RowFilter::False]),
            RowFilter::False
        );
        assert_eq!(owned("u", "a").negate().negate(), owned("u", "a"));
        assert_eq!(
            RowFilter::any([owned("u", "a"), owned("v", "a").negate()]).owner_fields(),
            vec!["u", "v"]
        );
    }
}
