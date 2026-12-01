//! Type-safe `*Query` builder: field predicates, connection filters, hops, composite WHERE.

mod composite_where;
mod connection_methods;
mod field_methods;
mod target;

use proc_macro2::TokenStream;
use quote::{format_ident, quote};

use crate::codegen::schema::SchemaContext;
use crate::codegen::utils::to_pascal_case;

use self::composite_where::generate_composite_key_where;
use self::connection_methods::collect_connection_hop_methods;
use self::field_methods::collect_field_query_methods;

/// Generate `Model::query`, the `*Query` struct, `IntoFuture`, and all builder methods.
pub fn generate_query_builder(
    schema: &SchemaContext,
) -> Result<TokenStream, Box<dyn std::error::Error>> {
    let struct_name = format_ident!("{}", to_pascal_case(&schema.table_name));
    let query_name = format_ident!("{}Query", struct_name);
    let table_name_lit = schema.table_name.as_str();

    let (where_methods, order_by_methods, distinct_methods) = collect_field_query_methods(schema);
    let (connection_methods, hop_methods) = collect_connection_hop_methods(schema);
    let composite_key_where_method = generate_composite_key_where(schema)?;
    // A declared `id` or `any` field already owns `where_id` / `where_any`.
    let id_any_methods = if schema
        .fields
        .iter()
        .any(|f| f.name == "id" || f.name == "any")
    {
        quote! {}
    } else {
        quote! {
            /// Filter on the primary key. Ordering predicates compare the bare id.
            pub fn where_id(mut self, predicate: valence::StringPredicate) -> Self {
                self.inner = self.inner.where_string("id".to_string(), predicate);
                self
            }

            /// Keep rows matching every filter of at least one of `groups`, AND-ed with this
            /// query's other filters. Each group is a query from the model's `query` that
            /// holds field filters only. No groups matches no rows.
            pub fn where_any(mut self, groups: Vec<Self>) -> Self {
                self.inner = self
                    .inner
                    .where_any(groups.into_iter().map(|g| g.inner.where_clauses).collect());
                self
            }
        }
    };

    Ok(quote! {
        impl #struct_name {
            /// Start a type-safe query with a declared data use.
            pub fn query(
                valence: &valence::Valence,
                purpose: valence::DataUsePurpose,
            ) -> #query_name<'_> {
                let _ = purpose;
                #query_name {
                    inner: valence::QueryCore::new(#table_name_lit.to_string()),
                    valence,
                }
            }
        }

        /// Query builder for #struct_name
        #[derive(Clone)]
        #[allow(dead_code)]
        pub struct #query_name<'a> {
            pub inner: valence::QueryCore,
            valence: &'a valence::Valence,
        }

        #[allow(dead_code)]
        impl<'a> #query_name<'a> {
            /// Build a query from an already-configured [`valence::QueryCore`].
            ///
            /// Used by cross-crate connection hops; the `valence` field is otherwise private.
            pub fn from_parts(inner: valence::QueryCore, valence: &'a valence::Valence) -> Self {
                Self { inner, valence }
            }

            /// Split into the underlying query core and valence handle.
            pub fn into_parts(self) -> (valence::QueryCore, &'a valence::Valence) {
                (self.inner, self.valence)
            }

            /// Keep only rows whose id is one of `ids`. An empty list matches no rows.
            pub fn where_id_in(mut self, ids: Vec<valence::RecordId>) -> Self {
                self.inner = self.inner.where_id_in(ids);
                self
            }

            #id_any_methods

            /// Count every readable row matching the query.
            pub async fn count(self, purpose: valence::DataUsePurpose) -> valence::Result<u64> {
                let groups = self.inner.count_values(None, self.valence, purpose).await?;
                Ok(groups.first().map_or(0, |g| g.rows))
            }

            /// Count every readable row matching the query, one group per value of
            /// `group_field`.
            pub async fn count_by(
                self,
                group_field: &str,
                purpose: valence::DataUsePurpose,
            ) -> valence::Result<Vec<valence::CountGroup>> {
                self.inner
                    .count_values(Some(group_field), self.valence, purpose)
                    .await
            }

            #(#where_methods)*

            #(#connection_methods)*

            #(#hop_methods)*

            #(#order_by_methods)*

            #(#distinct_methods)*

            #composite_key_where_method

            /// OR-combine another query's conditions with this one.
            /// Returns rows matching *either* set of WHERE conditions.
            pub fn union(mut self, other: Self) -> Self {
                self.inner = self.inner.union_with(other.inner);
                self
            }

            /// AND-combine another query's conditions with this one.
            /// Returns rows matching *both* sets of WHERE conditions.
            pub fn join(mut self, other: Self) -> Self {
                self.inner = self.inner.join_with(other.inner);
                self
            }

            /// Limit the number of returned rows
            pub fn limit(mut self, limit: u32) -> Self {
                self.inner = self.inner.limit(limit);
                self
            }

            /// Skip the first `offset` rows
            pub fn offset(mut self, offset: u32) -> Self {
                self.inner = self.inner.offset(offset);
                self
            }

            /// Execute the query and return the first result, or `None`
            pub async fn first(self) -> valence::Result<Option<#struct_name>> {
                let mut results = self.limit(1).await?;
                Ok(results.pop())
            }

            /// Execute the query and also return [`valence::QueryStats`].
            ///
            /// Rows match `.await`. `fetched` counts rows the backend returned for this
            /// window before read privacy, so it can exceed the rows returned; page
            /// until `fetched < limit`. Do not show it to users: it can reveal that
            /// hidden rows exist.
            pub async fn fetch_with_stats(self) -> valence::Result<(Vec<#struct_name>, valence::QueryStats)> {
                self.inner
                    .execute_with_stats(self.valence, valence::DataUsePurpose::framework_nested())
                    .await
            }
        }

        impl<'a> std::future::IntoFuture for #query_name<'a> {
            type Output = valence::Result<Vec<#struct_name>>;
            type IntoFuture = std::pin::Pin<Box<dyn std::future::Future<Output = Self::Output> + Send + 'a>>;

            fn into_future(self) -> Self::IntoFuture {
                Box::pin(async move {
                    self.inner.execute(self.valence, valence::DataUsePurpose::framework_nested()).await
                })
            }
        }
    })
}
