impl QueryCore {
    /// Add a WHERE clause for an integer field
    #[must_use]
    pub fn where_int(mut self, field: String, predicate: IntPredicate) -> Self {
        self.where_clauses.push(WhereClause::Int(field, predicate));
        self
    }

    /// Add a WHERE clause for a string field
    #[must_use]
    pub fn where_string(mut self, field: String, predicate: StringPredicate) -> Self {
        self.where_clauses
            .push(WhereClause::String(field, predicate));
        self
    }

    /// Add a WHERE clause for a datetime field
    #[must_use]
    pub fn where_datetime(mut self, field: String, predicate: DateTimePredicate) -> Self {
        self.where_clauses
            .push(WhereClause::DateTime(field, predicate));
        self
    }

    /// Add a WHERE clause for a record field
    #[must_use]
    pub fn where_record(mut self, field: String, predicate: RecordPredicate) -> Self {
        self.where_clauses
            .push(WhereClause::Record(field, predicate));
        self
    }

    /// Keep only rows whose primary key is one of `ids`. An empty list matches no rows.
    ///
    /// Loads a known set of rows in one query instead of one get each; read privacy still
    /// runs on every returned row.
    #[must_use]
    pub fn where_id_in(self, ids: Vec<crate::RecordId>) -> Self {
        self.where_record("id".to_string(), RecordPredicate::In(ids))
    }

    /// Keep rows that match every clause of at least one group: `(a AND b) OR (c)`.
    ///
    /// Unlike [`Self::union_with`], which ORs whole queries, this adds one term AND-ed with
    /// the query's other filters, so `owner = me AND (x OR y)` can be written. Groups hold
    /// field predicates only; an empty group, or a connection or hop filter inside one, fails
    /// with [`Error::Validation`] when the query compiles. No groups matches no rows.
    #[must_use]
    pub fn where_any(mut self, groups: Vec<Vec<WhereClause>>) -> Self {
        self.where_clauses.push(WhereClause::AnyOf(groups));
        self
    }

    /// Keyset cursor: keep rows that sort after (`Asc`) or before (`Desc`) the row whose
    /// `field` is `value` and whose id is `last_id`.
    ///
    /// Adds `(field > value) OR (field = value AND id > last_id)` (`<` for `Desc`) through
    /// [`Self::where_any`]. Order the query by `field` and then `id` in the same direction,
    /// and page with a limit and no offset. Rows whose `field` is null never match, so keyset
    /// paging suits required sort fields.
    #[must_use]
    pub fn after(
        self,
        field: &str,
        value: KeysetValue,
        last_id: crate::RecordId,
        direction: SortDirection,
    ) -> Self {
        let field = field.to_string();
        let (past, tie) = match value {
            KeysetValue::Int(v) => {
                let past = match direction {
                    SortDirection::Asc => IntPredicate::GreaterThan(v),
                    SortDirection::Desc => IntPredicate::LessThan(v),
                };
                (
                    WhereClause::Int(field.clone(), past),
                    WhereClause::Int(field, IntPredicate::Equals(v)),
                )
            }
            KeysetValue::String(v) => {
                let past = match direction {
                    SortDirection::Asc => StringPredicate::GreaterThan(v.clone()),
                    SortDirection::Desc => StringPredicate::LessThan(v.clone()),
                };
                (
                    WhereClause::String(field.clone(), past),
                    WhereClause::String(field, StringPredicate::Equals(v)),
                )
            }
            KeysetValue::DateTime(v) => {
                let past = match direction {
                    SortDirection::Asc => DateTimePredicate::After(v),
                    SortDirection::Desc => DateTimePredicate::Before(v),
                };
                (
                    WhereClause::DateTime(field.clone(), past),
                    WhereClause::DateTime(field, DateTimePredicate::Equals(v)),
                )
            }
            KeysetValue::Record(v) => {
                let past = match direction {
                    SortDirection::Asc => RecordPredicate::GreaterThan(v.clone()),
                    SortDirection::Desc => RecordPredicate::LessThan(v.clone()),
                };
                (
                    WhereClause::Record(field.clone(), past),
                    WhereClause::Record(field, RecordPredicate::Equals(v)),
                )
            }
        };
        let id_past = match direction {
            SortDirection::Asc => RecordPredicate::GreaterThan(last_id),
            SortDirection::Desc => RecordPredicate::LessThan(last_id),
        };
        self.where_any(vec![
            vec![past],
            vec![tie, WhereClause::Record("id".to_string(), id_past)],
        ])
    }

    /// Add a WHERE clause for null/not-null check on optional fields
    #[must_use]
    pub fn where_null(mut self, field: String, predicate: NullPredicate) -> Self {
        self.where_clauses.push(WhereClause::Null(field, predicate));
        self
    }

    /// Add a correlated semi-join (SurrealQL `SELECT … LIMIT 1` with `$parent`, not SQL `EXISTS`).
    #[must_use]
    pub fn where_connection_exists(
        mut self,
        from_field: String,
        to_table: String,
        subquery: QueryCore,
    ) -> Self {
        self.where_clauses.push(WhereClause::ConnectionExists {
            from_field,
            to_table,
            subquery: Box::new(subquery),
        });
        self
    }

    /// Correlated semi-join for reverse/HasMany: `to_table` rows with `reverse_field = $parent.id`.
    #[must_use]
    pub fn where_connection_exists_reverse(
        mut self,
        to_table: String,
        reverse_field: String,
        subquery: QueryCore,
    ) -> Self {
        self.where_clauses
            .push(WhereClause::ConnectionExistsReverse {
                to_table,
                reverse_field,
                subquery: Box::new(subquery),
            });
        self
    }

    /// Semi-join filter for ManyToMany connections.
    #[must_use]
    pub fn where_connection_exists_many_to_many(
        mut self,
        edge_table: String,
        to_table: String,
        subquery: QueryCore,
    ) -> Self {
        self.where_clauses
            .push(WhereClause::ConnectionExistsManyToMany {
                edge_table,
                to_table,
                subquery: Box::new(subquery),
            });
        self
    }

    /// Add a direct edge-membership filter for ManyToMany connections.
    #[must_use]
    pub fn where_connection_contains_many_to_many(
        mut self,
        edge_table: String,
        target: crate::RecordId,
    ) -> Self {
        self.where_clauses
            .push(WhereClause::ConnectionContainsManyToMany { edge_table, target });
        self
    }
}
