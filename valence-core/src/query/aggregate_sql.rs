//! SQL text for pushed-down aggregates: column references, bound parameters, and
//! [`RowFilter`] conditions for SQLite and Postgres.

use serde_json::Value;

use crate::privacy::RowFilter;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Dialect {
    Sqlite,
    Postgres,
}

pub(super) fn bind(params: &mut Vec<(String, Value)>, counter: &mut usize, value: Value) -> String {
    let key = format!("agg_{counter}");
    *counter += 1;
    params.push((key.clone(), value));
    key
}

/// A column reference that can't be read as a string literal or a reserved word.
///
/// SQLite reads an unknown double-quoted name as a string, so it gets backticks there.
pub(super) fn ident(dialect: Dialect, name: &str) -> String {
    match dialect {
        Dialect::Sqlite => format!("`{name}`"),
        Dialect::Postgres => format!("\"{name}\""),
    }
}

/// `json_extract(column, '$.key')`; the Postgres backend rewrites it to `->>`.
pub(super) fn json_field(dialect: Dialect, name: &str, key: &str) -> String {
    format!("json_extract({}, '$.{key}')", ident(dialect, name))
}

/// `filter` as a SQL condition. Every term is true or false, never NULL, so `NOT` is safe.
pub(super) fn row_filter_sql(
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
