//! Graph edge junction table operations (SQL strings + param helpers).

use valence_core::record_id::RecordId;

/// Insert edge row SQL.
pub fn relate_edge_sql() -> &'static str {
    "INSERT OR IGNORE INTO valence_edges (from_table, from_id, edge_type, to_table, to_id) \
     VALUES (?, ?, ?, ?, ?)"
}

/// Delete edge row SQL.
pub fn unrelate_edge_sql() -> &'static str {
    "DELETE FROM valence_edges WHERE from_table = ? AND from_id = ? AND edge_type = ? \
     AND to_table = ? AND to_id = ?"
}

/// List edge targets SQL.
pub fn get_edge_targets_sql() -> &'static str {
    "SELECT to_table, to_id FROM valence_edges \
     WHERE from_table = ? AND from_id = ? AND edge_type = ?"
}

pub fn ensure_edges_table() -> String {
    super::document::ensure_edges_table_ddl()
}

pub fn relate_edge(from: &RecordId, edge_table: &str, to: &RecordId) -> (String, Vec<String>) {
    (
        relate_edge_sql().to_string(),
        vec![
            from.table().to_string(),
            from.id().to_string(),
            edge_table.to_string(),
            to.table().to_string(),
            to.id().to_string(),
        ],
    )
}

pub fn unrelate_edge(from: &RecordId, edge_table: &str, to: &RecordId) -> (String, Vec<String>) {
    (
        unrelate_edge_sql().to_string(),
        vec![
            from.table().to_string(),
            from.id().to_string(),
            edge_table.to_string(),
            to.table().to_string(),
            to.id().to_string(),
        ],
    )
}

pub fn get_edge_targets(from: &RecordId, edge_table: &str) -> (String, Vec<String>) {
    (
        get_edge_targets_sql().to_string(),
        vec![
            from.table().to_string(),
            from.id().to_string(),
            edge_table.to_string(),
        ],
    )
}

/// Most source ids bound into one [`get_edge_targets_many_sql`] query.
///
/// Stays well under SQLite's oldest bound-parameter limit (999).
pub const EDGE_TARGETS_CHUNK: usize = 500;

/// SQL for the targets of `n` sources of one table: binds the edge type, the source
/// table, then `n` source ids. `postgres` picks `$n` placeholders instead of `?`.
pub fn get_edge_targets_many_sql(n: usize, postgres: bool) -> String {
    let placeholder = |i: usize| {
        if postgres {
            format!("${i}")
        } else {
            "?".to_string()
        }
    };
    let ids = (3..3 + n).map(placeholder).collect::<Vec<_>>().join(", ");
    format!(
        "SELECT from_id, to_table, to_id FROM valence_edges \
         WHERE edge_type = {} AND from_table = {} AND from_id IN ({ids})",
        placeholder(1),
        placeholder(2),
    )
}

/// Group `from` into per-table chunks of at most [`EDGE_TARGETS_CHUNK`] distinct ids.
///
/// Each chunk is `(table, ids)`; feed it to [`get_edge_targets_many_sql`] and hand the
/// rows to [`EdgeTargetsCollector::push`].
pub fn edge_target_chunks(from: &[RecordId]) -> Vec<(String, Vec<String>)> {
    let mut by_table: Vec<(String, Vec<String>)> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for source in from {
        if !seen.insert((source.table(), source.id())) {
            continue;
        }
        match by_table
            .iter_mut()
            .rev()
            .find(|(t, ids)| t == source.table() && ids.len() < EDGE_TARGETS_CHUNK)
        {
            Some((_, ids)) => ids.push(source.id().to_string()),
            None => by_table.push((source.table().to_string(), vec![source.id().to_string()])),
        }
    }
    by_table
}

/// Places edge rows read for many sources back in the caller's source order.
pub struct EdgeTargetsCollector<'a> {
    from: &'a [RecordId],
    rows: std::collections::HashMap<(String, String), Vec<RecordId>>,
}

impl<'a> EdgeTargetsCollector<'a> {
    /// Start collecting targets for `from`.
    pub fn new(from: &'a [RecordId]) -> Self {
        Self {
            from,
            rows: std::collections::HashMap::new(),
        }
    }

    /// Record one edge row of a source in `from_table`.
    pub fn push(&mut self, from_table: &str, from_id: String, to: RecordId) {
        self.rows
            .entry((from_table.to_string(), from_id))
            .or_default()
            .push(to);
    }

    /// One target list per source, in the order `from` listed them.
    pub fn finish(self) -> Vec<Vec<RecordId>> {
        self.from
            .iter()
            .map(|s| {
                self.rows
                    .get(&(s.table().to_string(), s.id().to_string()))
                    .cloned()
                    .unwrap_or_default()
            })
            .collect()
    }
}

/// Keyset page over `valence_edges` (SQLite `?` placeholders).
///
/// Binds, in order: edge type filter (twice), cursor flag, then the five cursor columns, then limit.
pub fn scan_edges_sqlite_sql() -> &'static str {
    "SELECT from_table, from_id, edge_type, to_table, to_id FROM valence_edges \
     WHERE (? IS NULL OR edge_type = ?) \
     AND (? = 0 OR (from_table, from_id, edge_type, to_table, to_id) > (?, ?, ?, ?, ?)) \
     ORDER BY from_table, from_id, edge_type, to_table, to_id LIMIT ?"
}

/// Keyset page over `valence_edges` (Postgres `$n` placeholders).
pub fn scan_edges_postgres_sql() -> &'static str {
    "SELECT from_table, from_id, edge_type, to_table, to_id FROM valence_edges \
     WHERE ($1::text IS NULL OR edge_type = $1) \
     AND (NOT $2 OR (from_table, from_id, edge_type, to_table, to_id) > ($3, $4, $5, $6, $7)) \
     ORDER BY from_table, from_id, edge_type, to_table, to_id LIMIT $8"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_sql_orders_by_full_primary_key() {
        for sql in [scan_edges_sqlite_sql(), scan_edges_postgres_sql()] {
            assert!(sql.contains("ORDER BY from_table, from_id, edge_type, to_table, to_id"));
        }
    }
}
