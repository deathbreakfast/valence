//! Shared Rust type / predicate tokens for trait definition and per-schema trait impls.

use proc_macro2::TokenStream;
use quote::{format_ident, quote};
use valence_core::SchemaField;

use crate::codegen::generators::rust_types::{parse_json_as, rust_type_tokens};

/// Resolve the Rust type for a field, handling enum / JsonAs fields.
pub fn rust_type_for_field(field: &SchemaField, context_name: &str) -> TokenStream {
    rust_type_tokens(field, context_name)
}

pub fn predicate_type_for(field_type: &str) -> TokenStream {
    if parse_json_as(field_type).is_some() {
        return quote! { valence::StringPredicate };
    }
    if field_type.starts_with("record<") && field_type.ends_with('>') {
        quote! { valence::RecordPredicate }
    } else {
        match field_type {
            "integer" => quote! { valence::IntPredicate },
            "datetime" => quote! { valence::DateTimePredicate },
            _ => quote! { valence::StringPredicate },
        }
    }
}

pub fn where_core_call_for(field_type: &str) -> proc_macro2::Ident {
    if field_type.starts_with("record<") && field_type.ends_with('>') {
        format_ident!("where_record")
    } else {
        match field_type {
            "integer" => format_ident!("where_int"),
            "datetime" => format_ident!("where_datetime"),
            _ => format_ident!("where_string"),
        }
    }
}

/// Rust value type and `KeysetValue` constructor for an `after_<field>` cursor, or `None`
/// for field types keyset paging doesn't cover.
pub fn keyset_value_for(field_type_str: &str) -> Option<(TokenStream, TokenStream)> {
    if field_type_str.starts_with("record<") && field_type_str.ends_with('>') {
        return Some((
            quote! { valence::RecordId },
            quote! { valence::KeysetValue::Record },
        ));
    }
    if field_type_str.starts_with("enum:") || field_type_str.starts_with("ext_enum:") {
        return Some((quote! { String }, quote! { valence::KeysetValue::String }));
    }
    match field_type_str {
        "integer" => Some((quote! { i64 }, quote! { valence::KeysetValue::Int })),
        "string" | "text" => Some((quote! { String }, quote! { valence::KeysetValue::String })),
        "datetime" => Some((
            quote! { chrono::DateTime<chrono::Utc> },
            quote! { valence::KeysetValue::DateTime },
        )),
        _ => None,
    }
}
