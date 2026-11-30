//! SQL pushdown for [`QueryCore::sum_values`] and [`QueryCore::count_values`].
//!
//! When the table's Read policy restates exactly as a [`RowFilter`] and nothing else in the
//! query needs a row in Rust, SQLite and Postgres run one `SELECT … GROUP BY` instead of the
//! row-loading scan. Pending-deletion rows live in the ownership table, so their
//! contributions are summed by id and subtracted rather than joined.

use std::collections::{HashMap, HashSet};

use serde_json::Value;

use crate::compiled_query::CompiledQuery;
use crate::currency::CurrencyCode;
use crate::error::{Error, Result};
use crate::known_engines::KnownEngines;
use crate::ownership::OwnershipService;
use crate::privacy::{PrivacyEvaluator, RowFilter};
use crate::runtime::Valence;
use crate::schema::SchemaRegistry;
use crate::storage_layout::{logical_type_to_storage, FieldStorage};

use super::sql_helpers::backend_schema_table;
use super::{QueryCore, SumGroup, WhereClause};

const ROWS: &str = "_agg_n";
const SUM: &str = "_agg_s";
const CURRENCY: &str = "_agg_cur";
const FIRST: &str = "_agg_first";

/// Pending-deletion ids per subtraction query. Each id adds two `OR` terms, and SQLite
/// refuses expressions nested deeper than 1000.
const PENDING_CHUNK: usize = 200;

/// Most `MIN(id)` re-reads for one group whose first rows are pending deletion before the
/// aggregate falls back to loading rows.
const FIRST_ROW_PROBES: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Dialect {
    Sqlite,
    Postgres,
}

/// What a pushed-down aggregate needs, decided before any query runs.
#[derive(Debug)]
pub(super) struct AggregatePlan {
    dialect: Dialect,
    filter: RowFilter,
    currency: bool,
    table: String,
}

/// One `(key, currency)` group as SQL returned it.
#[derive(Debug)]
struct Group {
    key: Option<String>,
    raw_key: Value,
    currency: Option<CurrencyCode>,
    rows: i128,
    sum: i128,
    /// Smallest id in the group, the row the row-loading scan reads first.
    first: Option<String>,
}

impl QueryCore {
    /// The pushdown plan for summing `field` (or counting rows when `None`) grouped by
    /// `group_by`, or `None` when the aggregate has to load rows.
    ///
    /// Pushdown needs a SQLite or Postgres backend, a registered schema whose summed and
    /// grouped fields carry no field read policy, no connection or hop filters, and a Read
    /// policy every rule of which has a [`RowFilter`].
    pub(super) fn aggregate_pushdown_plan(
        &self,
        field: Option<&str>,
        group_by: Option<&str>,
        valence: &Valence,
    ) -> Option<AggregatePlan> {
        if self.table.contains(',') || self.hop_source.is_some() {
            return None;
        }
        let plain_filters = self
            .where_clauses
            .iter()
            .chain(self.or_groups.iter().flatten())
            .all(is_plain_filter);
        if !plain_filters {
            return None;
        }
        let table = backend_schema_table(&self.table).to_string();
        let dialect = match valence.backend_for_table(&table).ok()?.engine_id() {
            KnownEngines::SQLITE => Dialect::Sqlite,
            KnownEngines::POSTGRES => Dialect::Postgres,
            _ => return None,
        };
        let schema = SchemaRegistry::global().get_schema(&table)?;
        // Storage of a schema field, and whether it has its own read policy.
        let field_info = |name: &str| -> Option<(FieldStorage, bool)> {
            let def = schema.schema.fields.iter().find(|f| f.name == name)?;
            let storage = logical_type_to_storage(&def.field_type).ok()?;
            let has_read_policy = def.policies.as_ref().is_some_and(|p| p.read.is_some());
            Some((storage, has_read_policy))
        };
        let currency = match field {
            None => false,
            Some(name) => match field_info(name)? {
                (_, true) => return None,
                (FieldStorage::Integer, false) => false,
                (FieldStorage::Currency, false) => true,
                _ => return None,
            },
        };
        if let Some(name) = group_by {
            if name == "id" {
                return None;
            }
            match field_info(name)? {
                (
                    FieldStorage::String
                    | FieldStorage::Integer
                    | FieldStorage::Boolean
                    | FieldStorage::Date,
                    false,
                ) => {}
                _ => return None,
            }
        }
        let filter = PrivacyEvaluator::entity_read_row_filter(schema, valence.actor())?;
        // Owner leaves compare stored text, which only string columns and `id` hold.
        for owner in filter.owner_fields() {
            if owner != "id" && field_info(owner)?.0 != FieldStorage::String {
                return None;
            }
        }
        Some(AggregatePlan {
            dialect,
            filter,
            currency,
            table,
        })
    }

    /// Run `plan` and return the groups the row-loading scan would return, or `Ok(None)`
    /// when pending deletions can't be resolved in SQL and the caller has to load rows.
    pub(super) async fn aggregate_pushdown(
        &self,
        plan: &AggregatePlan,
        field: Option<&str>,
        group_by: Option<&str>,
        valence: &Valence,
    ) -> Result<Option<Vec<SumGroup>>> {
        let Some(pending) =
            OwnershipService::pending_deletion_bare_ids_for_model(&plan.table, valence).await?
        else {
            return Ok(None);
        };
        let mut groups = self
            .run_aggregate(plan, field, group_by, None, valence)
            .await?;
        if !pending.is_empty() && !groups.is_empty() {
            let mut ids: Vec<String> = pending.iter().cloned().collect();
            ids.sort();
            for chunk in ids.chunks(PENDING_CHUNK) {
                let hidden = self
                    .run_aggregate(plan, field, group_by, Some(chunk), valence)
                    .await?;
                subtract(&mut groups, hidden);
            }
            groups.retain(|g| g.rows > 0);
            if group_by.is_some()
                && !self
                    .repair_first_rows(plan, field, group_by, &mut groups, &pending, valence)
                    .await?
            {
                return Ok(None);
            }
        }
        finish(groups, field).map(Some)
    }

    /// Move each group's `first` past rows that are pending deletion, so groups keep the
    /// order the row-loading scan reads them in. `Ok(false)` means the caller should load
    /// rows instead.
    async fn repair_first_rows(
        &self,
        plan: &AggregatePlan,
        field: Option<&str>,
        group_by: Option<&str>,
        groups: &mut [Group],
        pending: &HashSet<String>,
        valence: &Valence,
    ) -> Result<bool> {
        let mut moved = false;
        for group in groups.iter_mut() {
            let mut probes = 0;
            while let Some(first) = group.first.clone().filter(|id| pending.contains(id)) {
                if probes == FIRST_ROW_PROBES {
                    return Ok(false);
                }
                probes += 1;
                group.first = self
                    .first_id_after(plan, field, group_by, group, &first, valence)
                    .await?;
                moved = true;
            }
        }
        if moved {
            // Postgres may sort ids under a locale collation that Rust can't reproduce.
            if plan.dialect == Dialect::Postgres {
                return Ok(false);
            }
            groups.sort_by(|a, b| a.first.cmp(&b.first));
        }
        Ok(true)
    }

    /// Smallest readable id in `group` after `after`.
    async fn first_id_after(
        &self,
        plan: &AggregatePlan,
        field: Option<&str>,
        group_by: Option<&str>,
        group: &Group,
        after: &str,
        valence: &Valence,
    ) -> Result<Option<String>> {
        let (mut where_parts, mut params, mut counter) = self.aggregate_where(plan, field)?;
        if let Some(name) = group_by {
            let column = ident(plan.dialect, name);
            if group.raw_key.is_null() {
                where_parts.push(format!("{column} IS NULL"));
            } else {
                let key = bind(&mut params, &mut counter, group.raw_key.clone());
                where_parts.push(format!("{column} = ${key}"));
            }
        }
        if let (Some(name), Some(code)) = (field, group.currency) {
            let key = bind(&mut params, &mut counter, serde_json::to_value(code)?);
            where_parts.push(format!(
                "{} = ${key}",
                json_field(plan.dialect, name, "code")
            ));
        }
        let key = bind(&mut params, &mut counter, Value::String(after.to_string()));
        where_parts.push(format!("id > ${key}"));
        let sql = format!(
            "SELECT '#' || MIN(id) AS {FIRST} FROM {} WHERE {}",
            plan.table,
            where_parts.join(" AND ")
        );
        let rows = run(plan, CompiledQuery::new(sql, params), field, valence).await?;
        Ok(rows.first().and_then(first_id))
    }

    /// One aggregate query: every readable row, or with `ids` only those rows.
    async fn run_aggregate(
        &self,
        plan: &AggregatePlan,
        field: Option<&str>,
        group_by: Option<&str>,
        ids: Option<&[String]>,
        valence: &Valence,
    ) -> Result<Vec<Group>> {
        let core = match ids {
            Some(ids) => self.clone().where_id_in(
                ids.iter()
                    .map(|id| crate::RecordId::new(plan.table.as_str(), id.as_str()))
                    .collect(),
            ),
            None => self.clone(),
        };
        let (where_parts, params, _) = core.aggregate_where(plan, field)?;
        let mut select = Vec::new();
        let mut group_terms = Vec::new();
        if let Some(name) = group_by {
            let column = ident(plan.dialect, name);
            select.push(format!("{column} AS {column}"));
            group_terms.push(column);
        }
        if let (Some(name), true) = (field, plan.currency) {
            let code = json_field(plan.dialect, name, "code");
            select.push(format!("{code} AS {CURRENCY}"));
            group_terms.push(code);
        }
        select.push(format!("SUM(1) AS {ROWS}"));
        if let Some(name) = field {
            let value = if plan.currency {
                format!(
                    "CAST({} AS BIGINT)",
                    json_field(plan.dialect, name, "amount_minor")
                )
            } else {
                ident(plan.dialect, name)
            };
            select.push(format!("CAST(SUM({value}) AS TEXT) AS {SUM}"));
        }
        // `#` keeps SQLite from reading an id such as `12` back as a JSON number.
        select.push(format!("'#' || MIN(id) AS {FIRST}"));
        let mut sql = format!(
            "SELECT {} FROM {} WHERE {}",
            select.join(", "),
            plan.table,
            where_parts.join(" AND ")
        );
        if !group_terms.is_empty() {
            sql.push_str(&format!(
                " GROUP BY {} ORDER BY MIN(id)",
                group_terms.join(", ")
            ));
        }
        let rows = run(plan, CompiledQuery::new(sql, params), field, valence).await?;
        let mut groups = Vec::with_capacity(rows.len());
        for row in rows {
            let rows = int_cell(row.get(ROWS))?;
            if rows == 0 {
                // An ungrouped aggregate over no rows still returns one row of NULLs.
                continue;
            }
            let currency = match row.get(CURRENCY) {
                Some(code @ Value::String(_)) => {
                    Some(serde_json::from_value(code.clone()).map_err(|_| {
                        Error::Validation(format!(
                            "sum_values: {} must hold integers or currency amounts",
                            field.unwrap_or_default()
                        ))
                    })?)
                }
                _ => None,
            };
            let raw_key = group_by
                .and_then(|g| row.get(g).cloned())
                .unwrap_or(Value::Null);
            groups.push(Group {
                key: group_by.and_then(|g| super::types::sum_group_key(row.get(g))),
                raw_key,
                currency,
                rows,
                sum: if field.is_some() {
                    int_cell(row.get(SUM))?
                } else {
                    0
                },
                first: first_id(&row),
            });
        }
        Ok(groups)
    }

    /// The query's own `WHERE` terms, the Read filter, and `field IS NOT NULL` when summing,
    /// with the next free `agg_N` parameter number.
    #[allow(
        clippy::type_complexity,
        reason = "terms, their parameters, next parameter number"
    )]
    fn aggregate_where(
        &self,
        plan: &AggregatePlan,
        field: Option<&str>,
    ) -> Result<(Vec<String>, Vec<(String, Value)>, usize)> {
        let (mut where_parts, mut params) = self.sql_where_parts()?;
        let mut counter = 0;
        where_parts.push(row_filter_sql(
            &plan.filter,
            plan.dialect,
            &mut params,
            &mut counter,
        ));
        if let Some(name) = field {
            where_parts.push(format!("{} IS NOT NULL", ident(plan.dialect, name)));
        }
        Ok((where_parts, params, counter))
    }
}

/// A field predicate the backend evaluates in SQL, with nothing checked in Rust afterwards.
fn is_plain_filter(clause: &WhereClause) -> bool {
    match clause {
        WhereClause::Int(..)
        | WhereClause::String(..)
        | WhereClause::DateTime(..)
        | WhereClause::Record(..)
        | WhereClause::Null(..) => true,
        WhereClause::AnyOf(groups) => groups.iter().flatten().all(is_plain_filter),
        _ => false,
    }
}

async fn run(
    plan: &AggregatePlan,
    compiled: CompiledQuery,
    field: Option<&str>,
    valence: &Valence,
) -> Result<Vec<Value>> {
    let backend = valence.backend_for_table(&plan.table)?;
    backend
        .execute_compiled_query(&compiled)
        .await
        .map_err(|e| {
            // SQLite's SUM raises on i64 overflow where the row scan reports it.
            if e.to_string()
                .to_ascii_lowercase()
                .contains("integer overflow")
            {
                Error::Validation(format!(
                    "sum_values: {} sum overflowed i64",
                    field.unwrap_or_default()
                ))
            } else {
                e
            }
        })
}

/// Take `hidden` (pending-deletion rows) out of `groups`.
fn subtract(groups: &mut [Group], hidden: Vec<Group>) {
    let mut index: HashMap<(Option<String>, Option<CurrencyCode>), usize> = HashMap::new();
    for (i, group) in groups.iter().enumerate() {
        index.insert((group.key.clone(), group.currency), i);
    }
    for gone in hidden {
        if let Some(&i) = index.get(&(gone.key, gone.currency)) {
            groups[i].rows -= gone.rows;
            groups[i].sum -= gone.sum;
        }
    }
}

/// Merge `(key, currency)` groups into the scan's result: one group per key, in order.
fn finish(groups: Vec<Group>, field: Option<&str>) -> Result<Vec<SumGroup>> {
    let name = field.unwrap_or_default();
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(groups.len());
    for group in groups {
        if !seen.insert(group.key.clone()) {
            return Err(Error::Validation(format!(
                "sum_values: {name} mixes currencies within one group"
            )));
        }
        let sum = i64::try_from(group.sum)
            .map_err(|_| Error::Validation(format!("sum_values: {name} sum overflowed i64")))?;
        out.push(SumGroup {
            key: group.key,
            sum,
            currency: group.currency,
            rows: u64::try_from(group.rows).unwrap_or_default(),
        });
    }
    Ok(out)
}

/// An integer cell that SQLite may hand back as a number or as its text. NULL (which the
/// SQLite row mapper reads back as `""` for computed columns) is 0.
fn int_cell(value: Option<&Value>) -> Result<i128> {
    match value {
        None | Some(Value::Null) => Ok(0),
        Some(Value::String(s)) if s.is_empty() => Ok(0),
        Some(Value::Number(n)) => n
            .as_i64()
            .map(i128::from)
            .ok_or_else(|| Error::Internal(format!("aggregate returned non-integer {n}"))),
        Some(Value::String(s)) => s
            .trim()
            .parse::<i128>()
            .map_err(|_| Error::Internal(format!("aggregate returned non-integer {s:?}"))),
        Some(other) => Err(Error::Internal(format!(
            "aggregate returned non-integer {other}"
        ))),
    }
}

fn first_id(row: &Value) -> Option<String> {
    row.get(FIRST)?
        .as_str()?
        .strip_prefix('#')
        .map(str::to_string)
}

fn bind(params: &mut Vec<(String, Value)>, counter: &mut usize, value: Value) -> String {
    let key = format!("agg_{counter}");
    *counter += 1;
    params.push((key.clone(), value));
    key
}

/// A column reference that can't be read as a string literal or a reserved word.
///
/// SQLite reads an unknown double-quoted name as a string, so it gets backticks there.
fn ident(dialect: Dialect, name: &str) -> String {
    match dialect {
        Dialect::Sqlite => format!("`{name}`"),
        Dialect::Postgres => format!("\"{name}\""),
    }
}

/// `json_extract(column, '$.key')`; the Postgres backend rewrites it to `->>`.
fn json_field(dialect: Dialect, name: &str, key: &str) -> String {
    format!("json_extract({}, '$.{key}')", ident(dialect, name))
}

/// `filter` as a SQL condition. Every term is true or false, never NULL, so `NOT` is safe.
fn row_filter_sql(
    filter: &RowFilter,
    dialect: Dialect,
    params: &mut Vec<(String, Value)>,
    counter: &mut usize,
) -> String {
    match filter {
        RowFilter::True => "1 = 1".to_string(),
        RowFilter::False => "1 = 0".to_string(),
        RowFilter::OwnedBy { field, user_id } => {
            let col = ident(dialect, field);
            let key = bind(params, counter, Value::String(user_id.clone()));
            owner_sql(dialect, &col, &key)
        }
        RowFilter::Not(inner) => {
            format!("NOT ({})", row_filter_sql(inner, dialect, params, counter))
        }
        RowFilter::And(parts) | RowFilter::Or(parts) => {
            let joiner = if matches!(filter, RowFilter::And(_)) {
                " AND "
            } else {
                " OR "
            };
            let terms: Vec<String> = parts
                .iter()
                .map(|part| row_filter_sql(part, dialect, params, counter))
                .collect();
            match terms.len() {
                0 if joiner == " AND " => "1 = 1".to_string(),
                0 => "1 = 0".to_string(),
                _ => format!("({})", terms.join(joiner)),
            }
        }
    }
}

/// True when `col` names the user bound to `$key` the way `check_owner_by_field` reads it:
/// the whole value when it has no `:`, else the text between its first and second `:`.
/// `$key` never contains `:`, so on SQLite "the text after the first `:` is `$key` or starts
/// with `$key:`" says the same thing.
fn owner_sql(dialect: Dialect, col: &str, key: &str) -> String {
    match dialect {
        Dialect::Sqlite => format!(
            "({col} IS NOT NULL AND CASE WHEN instr({col}, ':') = 0 THEN {col} = ${key} \
             ELSE (substr({col}, instr({col}, ':') + 1) = ${key} \
             OR substr({col}, instr({col}, ':') + 1, length(${key}) + 1) = ${key} || ':') END)"
        ),
        Dialect::Postgres => format!(
            "({col} IS NOT NULL AND (CASE WHEN strpos({col}, ':') > 0 \
             THEN split_part({col}, ':', 2) ELSE {col} END) = ${key})"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::{owner_sql, row_filter_sql, Dialect};
    use crate::privacy::RowFilter;

    #[test]
    fn row_filter_sql_binds_each_owner_leaf() {
        let filter = RowFilter::all([
            RowFilter::OwnedBy {
                field: "user".into(),
                user_id: "alice".into(),
            }
            .negate(),
            RowFilter::any([
                RowFilter::OwnedBy {
                    field: "id".into(),
                    user_id: "alice".into(),
                },
                RowFilter::False,
            ]),
        ]);
        let mut params = Vec::new();
        let mut counter = 0;
        let sql = row_filter_sql(&filter, Dialect::Postgres, &mut params, &mut counter);
        assert!(sql.starts_with("(NOT ((\"user\" IS NOT NULL"), "{sql}");
        assert!(sql.contains("split_part(\"id\", ':', 2)"), "{sql}");
        assert_eq!(params.len(), 2);
        assert_eq!(params[1].0, "agg_1");
        assert!(!sql.to_ascii_uppercase().contains("COUNT("));
    }

    #[test]
    fn constants_and_empty_groups() {
        let mut params = Vec::new();
        let mut counter = 0;
        let mut sql = |f: RowFilter| row_filter_sql(&f, Dialect::Sqlite, &mut params, &mut counter);
        assert_eq!(sql(RowFilter::True), "1 = 1");
        assert_eq!(sql(RowFilter::False), "1 = 0");
        assert_eq!(sql(RowFilter::And(Vec::new())), "1 = 1");
        assert_eq!(sql(RowFilter::Or(Vec::new())), "1 = 0");
    }

    #[test]
    fn sqlite_owner_sql_uses_backticks() {
        let sql = owner_sql(Dialect::Sqlite, "`user`", "agg_0");
        assert!(sql.starts_with("(`user` IS NOT NULL AND CASE WHEN instr(`user`, ':') = 0"));
        assert!(sql.contains("length($agg_0) + 1) = $agg_0 || ':'"));
    }
}
