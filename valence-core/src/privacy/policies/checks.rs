//! Internal predicate functions backing reusable privacy rules.

use crate::actor::Actor;
use crate::privacy::RowFilter;
use serde_json::Value as JsonValue;

pub(super) fn public_read_check(_record: &JsonValue, _viewer: &Actor) -> bool {
    true
}

pub(super) fn authenticated_check(_record: &JsonValue, viewer: &Actor) -> bool {
    viewer.is_user() || viewer.is_system() || viewer.is_service_user()
}

pub(super) fn system_only_check(_record: &JsonValue, viewer: &Actor) -> bool {
    viewer.is_system()
}

pub(super) fn block_all_check(_record: &JsonValue, _viewer: &Actor) -> bool {
    true
}

pub(super) fn owner_by_id_check(record: &JsonValue, viewer: &Actor) -> bool {
    super::definitions::owner::check_owner_by_field(record, viewer, "id")
}

pub(super) fn owner_by_user_field_check(record: &JsonValue, viewer: &Actor) -> bool {
    super::definitions::owner::check_owner_by_field(record, viewer, "user")
}

/// [`RowFilter`] for a rule whose `check` is one of the built-ins above, or `None`.
///
/// Rules are matched by function address. Two functions only share an address when the
/// compiler merged identical code, which behaves the same, and a missed match only means
/// the caller loads rows instead of pushing the filter down.
pub(crate) fn builtin_read_row_filter(
    check: fn(&JsonValue, &Actor) -> bool,
    viewer: &Actor,
) -> Option<RowFilter> {
    type Check = fn(&JsonValue, &Actor) -> bool;
    let is = |builtin: Check| std::ptr::fn_addr_eq(check, builtin);
    if is(public_read_check) || is(block_all_check) {
        Some(RowFilter::True)
    } else if is(authenticated_check) {
        Some(constant(authenticated_check(&JsonValue::Null, viewer)))
    } else if is(system_only_check) {
        Some(constant(system_only_check(&JsonValue::Null, viewer)))
    } else if is(owner_by_user_field_check) {
        Some(RowFilter::owned_by("user", viewer))
    } else if is(owner_by_id_check) {
        Some(RowFilter::owned_by("id", viewer))
    } else {
        None
    }
}

fn constant(matches: bool) -> RowFilter {
    if matches {
        RowFilter::True
    } else {
        RowFilter::False
    }
}
