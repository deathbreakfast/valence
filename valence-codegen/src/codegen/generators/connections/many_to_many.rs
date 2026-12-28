//! ManyToMany: concrete model targets vs trait targets (`RecordId`-based).

use proc_macro2::TokenStream;
use quote::{format_ident, quote};
use valence_core::SchemaConnection;

use super::common::connection_target_type;

pub(super) fn push_many_to_many_concrete_methods(
    conn: &SchemaConnection,
    methods: &mut Vec<TokenStream>,
) {
    let Some(edge_table) = conn.edge_table.as_ref() else {
        return;
    };
    let conn_name = &conn.from_field;
    let target_type = connection_target_type(conn);

    let get_method_name = format_ident!("get_{}", conn_name);
    let edge_table_lit = edge_table.as_str();
    let to_table_lit = conn.to_table.as_str();

    methods.push(quote! {
        /// Navigate the `#conn_name` connection (ManyToMany) with a declared data use.
        pub async fn #get_method_name(
            &self,
            valence: &valence::Valence,
            purpose: valence::DataUsePurpose,
        ) -> valence::Result<Vec<#target_type>> {
            let from_rid = self.id().ok_or_else(|| valence::Error::Validation("Record has no id".into()))?;
            let ids = valence
                .get_many_to_many_target_record_ids(from_rid, #edge_table_lit, purpose)
                .await?;
            let mut results = Vec::new();
            for out_rid in ids {
                if out_rid.table() != #to_table_lit {
                    continue;
                }
                let id = valence::extract_id_from_record(&out_rid)?;
                let row = <#target_type as valence::Model>::get(&id, valence, purpose).await?;
                if let Some(row) = row {
                    results.push(row);
                }
            }
            Ok(results)
        }
    });

    let many_method_name = format_ident!("{}_target_ids_for", conn_name);
    methods.push(quote! {
        /// Target ids of the `#conn_name` connection (ManyToMany) for many rows at once.
        ///
        /// Reads every row's edges in one backend call where the backend supports it (SQLite,
        /// Postgres, in-memory) and returns one list per row, in `rows` order, keeping only
        /// targets in the connection's table. Takes rows rather than ids so it only reads
        /// edges of rows the caller has already loaded under its Read policy. The targets
        /// themselves are not checked: load them with `Model::get` so their Read policy
        /// applies.
        ///
        /// # Errors
        ///
        /// `Error::Validation` when a row has no id; otherwise any backend error.
        pub async fn #many_method_name(
            rows: &[Self],
            valence: &valence::Valence,
            purpose: valence::DataUsePurpose,
        ) -> valence::Result<Vec<Vec<valence::RecordId>>> {
            let from = rows
                .iter()
                .map(|row| {
                    row.id()
                        .cloned()
                        .ok_or_else(|| valence::Error::Validation("Record has no id".into()))
                })
                .collect::<valence::Result<Vec<_>>>()?;
            let targets = valence
                .get_many_to_many_target_record_ids_many(&from, #edge_table_lit, purpose)
                .await?;
            Ok(targets
                .into_iter()
                .map(|ids| {
                    ids.into_iter()
                        .filter(|rid| rid.table() == #to_table_lit)
                        .collect()
                })
                .collect())
        }
    });

    let singular = conn_name.strip_suffix('s').unwrap_or(conn_name);
    let relate_name = format_ident!("relate_to_{}", singular);
    let unrelate_name = format_ident!("unrelate_from_{}", singular);

    methods.push(quote! {
        /// Create a ManyToMany edge (checks the stored record's update privacy) with a declared data use.
        pub async fn #relate_name(
            &self,
            target: &#target_type,
            valence: &valence::Valence,
            purpose: valence::DataUsePurpose,
        ) -> valence::Result<()> {
            let from_rid = self.id().ok_or_else(|| valence::Error::Validation("Record has no id".into()))?;
            let to_rid = target.id().ok_or_else(|| valence::Error::Validation("Target has no id".into()))?;
            // Check the stored row, not `self`: a deserialized or forged record can carry
            // someone else's id with the caller's owner field.
            let stored_id = valence::extract_id_from_record(from_rid)?;
            let stored = <Self as valence::Model>::get(
                &stored_id,
                valence,
                valence::DataUsePurpose::framework_nested(),
            )
            .await?
            .ok_or_else(|| valence::Error::NotFound(format!("{}:{}", from_rid.table(), stored_id)))?;
            stored.check_update_privacy(valence).await?;
            valence
                .relate_edge(#edge_table_lit, from_rid, to_rid, purpose)
                .await
        }

        /// Remove a ManyToMany edge (checks the stored record's update privacy) with a declared data use.
        pub async fn #unrelate_name(
            &self,
            target: &#target_type,
            valence: &valence::Valence,
            purpose: valence::DataUsePurpose,
        ) -> valence::Result<()> {
            let from_rid = self.id().ok_or_else(|| valence::Error::Validation("Record has no id".into()))?;
            let to_rid = target.id().ok_or_else(|| valence::Error::Validation("Target has no id".into()))?;
            // Check the stored row, not `self`: a deserialized or forged record can carry
            // someone else's id with the caller's owner field.
            let stored_id = valence::extract_id_from_record(from_rid)?;
            let stored = <Self as valence::Model>::get(
                &stored_id,
                valence,
                valence::DataUsePurpose::framework_nested(),
            )
            .await?
            .ok_or_else(|| valence::Error::NotFound(format!("{}:{}", from_rid.table(), stored_id)))?;
            stored.check_update_privacy(valence).await?;
            valence
                .unrelate_edge(#edge_table_lit, from_rid, to_rid, purpose)
                .await
        }
    });
}

pub(super) fn push_many_to_many_trait_target_methods(
    conn: &SchemaConnection,
    methods: &mut Vec<TokenStream>,
) {
    let Some(edge_table) = conn.edge_table.as_ref() else {
        return;
    };
    let conn_name = &conn.from_field;
    let get_method_name = format_ident!("get_{}_record_ids", conn_name);
    let edge_table_lit = edge_table.as_str();
    let target_trait_lit = conn.target_trait.as_deref().unwrap_or_default();

    methods.push(quote! {
        /// Navigate the `#conn_name` connection (ManyToMany trait target) with a declared data use.
        /// Returns target [`valence::RecordId`] values so callers can resolve concrete models by table.
        pub async fn #get_method_name(
            &self,
            valence: &valence::Valence,
            purpose: valence::DataUsePurpose,
        ) -> valence::Result<Vec<valence::RecordId>> {
            let from_rid = self.id().ok_or_else(|| valence::Error::Validation("Record has no id".into()))?;
            let allowed_tables = valence::TraitRegistry::global()
                .tables_for_trait(#target_trait_lit)
                .into_iter()
                .map(str::to_string)
                .collect::<std::collections::HashSet<_>>();
            let ids = valence
                .get_many_to_many_target_record_ids(from_rid, #edge_table_lit, purpose)
                .await?;
            Ok(ids
                .into_iter()
                .filter(|rid| allowed_tables.contains(rid.table()))
                .collect())
        }
    });

    let singular = conn_name.strip_suffix('s').unwrap_or(conn_name);
    let relate_name = format_ident!("relate_to_{}_record", singular);
    let unrelate_name = format_ident!("unrelate_from_{}_record", singular);

    methods.push(quote! {
        /// Create a ManyToMany edge to a trait target (checks the stored record's update privacy) with a declared data use.
        pub async fn #relate_name(
            &self,
            target: &valence::RecordId,
            valence: &valence::Valence,
            purpose: valence::DataUsePurpose,
        ) -> valence::Result<()> {
            let from_rid = self.id().ok_or_else(|| valence::Error::Validation("Record has no id".into()))?;
            let allowed_tables = valence::TraitRegistry::global().tables_for_trait(#target_trait_lit);
            if !allowed_tables.iter().any(|table| *table == target.table()) {
                let _ = purpose;
                return Err(valence::Error::Validation(format!(
                    "Target table '{}' does not implement trait '{}'",
                    target.table(),
                    #target_trait_lit
                )));
            }
            // Check the stored row, not `self`: a deserialized or forged record can carry
            // someone else's id with the caller's owner field.
            let stored_id = valence::extract_id_from_record(from_rid)?;
            let stored = <Self as valence::Model>::get(
                &stored_id,
                valence,
                valence::DataUsePurpose::framework_nested(),
            )
            .await?
            .ok_or_else(|| valence::Error::NotFound(format!("{}:{}", from_rid.table(), stored_id)))?;
            stored.check_update_privacy(valence).await?;
            valence
                .relate_edge(#edge_table_lit, from_rid, target, purpose)
                .await
        }

        /// Remove a ManyToMany edge from a trait target (checks the stored record's update privacy) with a declared data use.
        pub async fn #unrelate_name(
            &self,
            target: &valence::RecordId,
            valence: &valence::Valence,
            purpose: valence::DataUsePurpose,
        ) -> valence::Result<()> {
            let from_rid = self.id().ok_or_else(|| valence::Error::Validation("Record has no id".into()))?;
            // Check the stored row, not `self`: a deserialized or forged record can carry
            // someone else's id with the caller's owner field.
            let stored_id = valence::extract_id_from_record(from_rid)?;
            let stored = <Self as valence::Model>::get(
                &stored_id,
                valence,
                valence::DataUsePurpose::framework_nested(),
            )
            .await?
            .ok_or_else(|| valence::Error::NotFound(format!("{}:{}", from_rid.table(), stored_id)))?;
            stored.check_update_privacy(valence).await?;
            valence
                .unrelate_edge(#edge_table_lit, from_rid, target, purpose)
                .await
        }
    });
}
