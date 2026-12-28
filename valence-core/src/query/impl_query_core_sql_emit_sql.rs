/// Escape `\`, `%`, and `_` so user literals are not LIKE wildcards.
fn escape_like_pattern(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' | '%' | '_' => {
                out.push('\\');
                out.push(c);
            }
            _ => out.push(c),
        }
    }
    out
}

impl QueryCore {
    fn clause_to_condition_sql(
        clause: &WhereClause,
        table: &str,
        param_counter: &mut usize,
    ) -> Result<(String, Vec<(String, serde_json::Value)>)> {
        match clause {
            WhereClause::Int(field, pred) => {
                Ok(Self::int_clause_sql_doc(field, pred, param_counter))
            }
            WhereClause::String(field, pred) => {
                Ok(Self::string_clause_sql_sql(field, pred, table, param_counter))
            }
            WhereClause::DateTime(field, pred) => {
                Ok(Self::datetime_clause_sql_doc(field, pred, param_counter))
            }
            WhereClause::Record(field, pred) => {
                Ok(Self::record_clause_sql_sql(field, pred, param_counter))
            }
            WhereClause::Null(field, pred) => Ok((
                Self::null_clause_sql_doc(field, *pred),
                Vec::new(),
            )),
            WhereClause::ConnectionExists {
                from_field,
                subquery,
                ..
            } => Self::connection_exists_clause_sql_dialect(
                from_field,
                subquery,
                &format!("ce{}", *param_counter),
                param_counter,
            ),
            WhereClause::ConnectionExistsReverse {
                reverse_field,
                subquery,
                ..
            } => Self::connection_exists_reverse_clause_sql_dialect(
                reverse_field,
                subquery,
                &format!("cer{}", *param_counter),
                param_counter,
                table,
            ),
            WhereClause::ConnectionExistsManyToMany {
                edge_table,
                subquery,
                ..
            } => {
                crate::safe_ident::assert_registered_edge_ident(edge_table)?;
                Self::connection_exists_m2m_clause_sql_dialect(
                    edge_table,
                    subquery,
                    &format!("cemtm{}", *param_counter),
                    param_counter,
                )
            }
            WhereClause::ConnectionContainsManyToMany { edge_table, target } => {
                crate::safe_ident::assert_registered_edge_ident(edge_table)?;
                Ok(Self::connection_contains_m2m_clause_sql_dialect(
                    edge_table,
                    target,
                    param_counter,
                ))
            }
            WhereClause::Hop(hop) => Self::hop_clause_sql_dialect(hop, table, param_counter),
            WhereClause::AnyOf(groups) => {
                let mut terms = Vec::with_capacity(groups.len());
                let mut params = Vec::new();
                for group in groups {
                    super::any_of::check_group(group)?;
                    let (conditions, mut group_params) =
                        Self::clauses_to_conditions_sql(group, table, param_counter)?;
                    params.append(&mut group_params);
                    terms.push(super::any_of::join_group(&conditions));
                }
                Ok((super::any_of::join_terms(&terms, "1 = 0"), params))
            }
        }
    }

    fn clauses_to_conditions_sql(
        clauses: &[WhereClause],
        table: &str,
        param_counter: &mut usize,
    ) -> Result<(Vec<String>, Vec<(String, serde_json::Value)>)> {
        let mut conditions = Vec::new();
        let mut params = Vec::new();
        for clause in clauses {
            let (condition, mut clause_params) =
                Self::clause_to_condition_sql(clause, table, param_counter)?;
            params.append(&mut clause_params);
            conditions.push(condition);
        }
        Ok((conditions, params))
    }

    fn int_clause_sql_doc(
        field: &str,
        pred: &IntPredicate,
        param_counter: &mut usize,
    ) -> (String, Vec<(String, serde_json::Value)>) {
        let col = super::sql_document::sql_doc_column(field);
        // JSON subpaths (e.g. Currency amount_minor) need a numeric cast so
        // Postgres `->>` text compares as integers; SQLite json_extract already
        // returns JSON numbers but CAST is harmless.
        let expr = if super::sql_document::is_json_subpath(field) {
            format!("CAST({col} AS INTEGER)")
        } else {
            col
        };
        let param_key = Self::next_param_key(param_counter);
        let (op, value) = match pred {
            IntPredicate::Equals(v) => ("=", serde_json::Value::Number((*v).into())),
            IntPredicate::GreaterThan(v) => (">", serde_json::Value::Number((*v).into())),
            IntPredicate::GreaterThanOrEqual(v) => (">=", serde_json::Value::Number((*v).into())),
            IntPredicate::LessThan(v) => ("<", serde_json::Value::Number((*v).into())),
            IntPredicate::LessThanOrEqual(v) => ("<=", serde_json::Value::Number((*v).into())),
        };
        let params = vec![(param_key.clone(), value)];
        (format!("{expr} {op} ${param_key}"), params)
    }

    fn datetime_clause_sql_doc(
        field: &str,
        pred: &DateTimePredicate,
        param_counter: &mut usize,
    ) -> (String, Vec<(String, serde_json::Value)>) {
        let col = super::sql_document::sql_doc_column(field);
        let param_key = Self::next_param_key(param_counter);
        let (op, value) = match pred {
            DateTimePredicate::Equals(dt) => (
                "=",
                serde_json::Value::Number(dt.timestamp_millis().into()),
            ),
            DateTimePredicate::After(dt) => (
                ">",
                serde_json::Value::Number(dt.timestamp_millis().into()),
            ),
            DateTimePredicate::Before(dt) => (
                "<",
                serde_json::Value::Number(dt.timestamp_millis().into()),
            ),
        };
        let params = vec![(param_key.clone(), value)];
        (format!("{col} {op} ${param_key}"), params)
    }

    fn null_clause_sql_doc(field: &str, pred: NullPredicate) -> String {
        let col = super::sql_document::sql_doc_column(field);
        match pred {
            NullPredicate::IsNone => format!("{col} IS NULL"),
            NullPredicate::IsSome => format!("{col} IS NOT NULL"),
        }
    }

    fn string_clause_sql_sql(
        field: &str,
        pred: &StringPredicate,
        table: &str,
        param_counter: &mut usize,
    ) -> (String, Vec<(String, serde_json::Value)>) {
        if field == "id" {
            match pred {
                StringPredicate::Equals(s) => {
                    return Self::string_equals_id_clause_sql_sql(table, s, param_counter);
                }
                StringPredicate::NotEquals(s) => {
                    let (sql, params) =
                        Self::string_equals_id_clause_sql_sql(table, s, param_counter);
                    // The primary key is never null, so a plain negation is enough.
                    return (format!("NOT ({sql})"), params);
                }
                StringPredicate::In(values) => {
                    return Self::string_in_clause_sql_sql("id", values, param_counter, true);
                }
                StringPredicate::LessThan(s)
                | StringPredicate::LessThanOrEqual(s)
                | StringPredicate::GreaterThan(s)
                | StringPredicate::GreaterThanOrEqual(s) => {
                    let op = match pred {
                        StringPredicate::LessThan(_) => "<",
                        StringPredicate::LessThanOrEqual(_) => "<=",
                        StringPredicate::GreaterThan(_) => ">",
                        _ => ">=",
                    };
                    return Self::id_order_clause_sql_sql(op, s, param_counter);
                }
                _ => {}
            }
        }
        let col = super::sql_document::sql_doc_column(field);
        if let StringPredicate::In(values) = pred {
            return Self::string_in_clause_sql_sql(field, values, param_counter, false);
        }
        let param_key = Self::next_param_key(param_counter);
        if let StringPredicate::NotEquals(s) = pred {
            let params = vec![(param_key.clone(), serde_json::Value::String(s.clone()))];
            return (
                format!("({col} IS NULL OR {col} != ${param_key})"),
                params,
            );
        }
        let (op, value, like_escape) = match pred {
            StringPredicate::Equals(s) => ("=", serde_json::Value::String(s.clone()), false),
            StringPredicate::NotEquals(_) | StringPredicate::In(_) => {
                unreachable!("handled above")
            }
            StringPredicate::Contains(s) => (
                "LIKE",
                serde_json::Value::String(format!("%{}%", escape_like_pattern(s))),
                true,
            ),
            StringPredicate::StartsWith(s) => (
                "LIKE",
                serde_json::Value::String(format!("{}%", escape_like_pattern(s))),
                true,
            ),
            StringPredicate::EndsWith(s) => (
                "LIKE",
                serde_json::Value::String(format!("%{}", escape_like_pattern(s))),
                true,
            ),
            StringPredicate::LessThan(s) => ("<", serde_json::Value::String(s.clone()), false),
            StringPredicate::LessThanOrEqual(s) => {
                ("<=", serde_json::Value::String(s.clone()), false)
            }
            StringPredicate::GreaterThan(s) => (">", serde_json::Value::String(s.clone()), false),
            StringPredicate::GreaterThanOrEqual(s) => {
                (">=", serde_json::Value::String(s.clone()), false)
            }
        };
        let params = vec![(param_key.clone(), value)];
        let sql = if like_escape {
            format!("{col} {op} ${param_key} ESCAPE '\\'")
        } else {
            format!("{col} {op} ${param_key}")
        };
        (sql, params)
    }

    fn string_equals_id_clause_sql_sql(
        _table: &str,
        s: &str,
        param_counter: &mut usize,
    ) -> (String, Vec<(String, serde_json::Value)>) {
        let bare = s
            .rsplit_once(':')
            .map_or_else(|| s.to_string(), |(_, id)| id.to_string());
        let id_key = Self::next_param_key(param_counter);
        let params = vec![(id_key.clone(), serde_json::Value::String(bare))];
        (format!("id = ${id_key}"), params)
    }

    /// `id {op} $bare`: the primary key column holds the bare id.
    fn id_order_clause_sql_sql(
        op: &str,
        s: &str,
        param_counter: &mut usize,
    ) -> (String, Vec<(String, serde_json::Value)>) {
        let bare = s
            .rsplit_once(':')
            .map_or_else(|| s.to_string(), |(_, id)| id.to_string());
        let id_key = Self::next_param_key(param_counter);
        let params = vec![(id_key.clone(), serde_json::Value::String(bare))];
        (format!("id {op} ${id_key}"), params)
    }

    /// `field IN` as one flat `OR` group of `=` terms, which the document-row filter reads as
    /// "any term matches". An empty list matches nothing. `bare_id` strips a `table:` prefix, for
    /// the primary key.
    fn string_in_clause_sql_sql(
        field: &str,
        values: &[String],
        param_counter: &mut usize,
        bare_id: bool,
    ) -> (String, Vec<(String, serde_json::Value)>) {
        if values.is_empty() {
            return ("1 = 0".to_string(), Vec::new());
        }
        let col = super::sql_document::sql_doc_column(field);
        let mut terms = Vec::with_capacity(values.len());
        let mut params = Vec::with_capacity(values.len());
        for v in values {
            let key = Self::next_param_key(param_counter);
            terms.push(format!("{col} = ${key}"));
            let value = if bare_id {
                v.rsplit_once(':').map_or(v.as_str(), |(_, id)| id)
            } else {
                v.as_str()
            };
            params.push((key, serde_json::Value::String(value.to_string())));
        }
        (format!("({})", terms.join(" OR ")), params)
    }

    fn record_clause_sql_sql(
        field: &str,
        pred: &RecordPredicate,
        param_counter: &mut usize,
    ) -> (String, Vec<(String, serde_json::Value)>) {
        let col = super::sql_document::sql_doc_column(field);
        let rids = match pred {
            RecordPredicate::Equals(rid) => std::slice::from_ref(rid),
            RecordPredicate::In(rids) => rids.as_slice(),
            RecordPredicate::GreaterThan(rid) | RecordPredicate::LessThan(rid) => {
                let op = if matches!(pred, RecordPredicate::GreaterThan(_)) {
                    ">"
                } else {
                    "<"
                };
                if field == "id" {
                    return Self::id_order_clause_sql_sql(op, rid.id(), param_counter);
                }
                // Record links persist as `table:id` text.
                let key = Self::next_param_key(param_counter);
                let params = vec![(
                    key.clone(),
                    serde_json::Value::String(format!("{}:{}", rid.table(), rid.id())),
                )];
                return (format!("{col} {op} ${key}"), params);
            }
        };
        if rids.is_empty() {
            return ("1 = 0".to_string(), Vec::new());
        }
        // One flat OR group, which the document-row filter reads as "any term matches".
        let mut terms = Vec::with_capacity(rids.len());
        let mut params = Vec::with_capacity(rids.len() * 2);
        for rid in rids {
            let rid_key = Self::next_param_key(param_counter);
            let bare_key = Self::next_param_key(param_counter);
            terms.push(format!("{col} = ${rid_key} OR {col} = ${bare_key}"));
            params.push((
                rid_key,
                serde_json::Value::String(format!("{}:{}", rid.table(), rid.id())),
            ));
            params.push((bare_key, serde_json::Value::String(rid.id().to_string())));
        }
        (format!("({})", terms.join(" OR ")), params)
    }
}
