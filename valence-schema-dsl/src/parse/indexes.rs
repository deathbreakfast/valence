//! `indexes: [name: { columns: [a, lower(b), c desc], method: trigram }]` for
//! `valence_schema!` and `valence_trait_schema!`.

use syn::punctuated::Punctuated;
use syn::{
    braced, bracketed, parenthesized,
    parse::{Parse, ParseStream},
    token, Ident, Result, Token,
};

/// One lowered index declaration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedIndex {
    pub name: String,
    pub parts: Vec<ParsedIndexPart>,
    /// `method: trigram` (Postgres `pg_trgm` GIN); B-tree otherwise.
    pub trigram: bool,
}

/// One column or `lower(col)` / `upper(col)` expression of an index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedIndexPart {
    pub field: String,
    /// `"lower"` or `"upper"` when the part wraps the field in that function.
    pub function: Option<String>,
    pub desc: bool,
}

/// `indexes: [ ... ]`
pub struct IndexesConfig {
    _bracket: token::Bracket,
    pub entries: Punctuated<IndexEntry, Token![,]>,
}

impl Parse for IndexesConfig {
    fn parse(input: ParseStream) -> Result<Self> {
        let content;
        Ok(IndexesConfig {
            _bracket: bracketed!(content in input),
            entries: content.parse_terminated(IndexEntry::parse, Token![,])?,
        })
    }
}

/// `name: { columns: [...], method: ... }`
pub struct IndexEntry {
    pub name: Ident,
    pub columns: Option<Vec<IndexPartSyntax>>,
    pub method: Option<Ident>,
}

/// `field`, `field desc`, `lower(field)`, `lower(field) desc`
pub struct IndexPartSyntax {
    pub field: Ident,
    pub function: Option<Ident>,
    pub order: Option<Ident>,
}

impl Parse for IndexPartSyntax {
    fn parse(input: ParseStream) -> Result<Self> {
        let first: Ident = input.parse()?;
        let (field, function) = if input.peek(token::Paren) {
            let inner;
            parenthesized!(inner in input);
            let field: Ident = inner.parse()?;
            if !inner.is_empty() {
                return Err(inner.error("index expressions take one field: `lower(field)`"));
            }
            (field, Some(first))
        } else {
            (first, None)
        };
        let order = if input.peek(Ident) {
            Some(input.parse()?)
        } else {
            None
        };
        Ok(IndexPartSyntax {
            field,
            function,
            order,
        })
    }
}

impl Parse for IndexEntry {
    fn parse(input: ParseStream) -> Result<Self> {
        let name: Ident = input.parse()?;
        input.parse::<Token![:]>()?;
        let body;
        braced!(body in input);
        let mut columns = None;
        let mut method = None;
        while !body.is_empty() {
            let key: Ident = body.parse()?;
            body.parse::<Token![:]>()?;
            match key.to_string().as_str() {
                "columns" if columns.is_none() => {
                    let list;
                    bracketed!(list in body);
                    let parts: Punctuated<IndexPartSyntax, Token![,]> =
                        list.parse_terminated(IndexPartSyntax::parse, Token![,])?;
                    columns = Some(parts.into_iter().collect());
                }
                "method" if method.is_none() => method = Some(body.parse()?),
                "columns" | "method" => {
                    return Err(syn::Error::new(key.span(), format!("duplicate `{key}`")));
                }
                _ => {
                    return Err(syn::Error::new(
                        key.span(),
                        format!("Unknown index key: {key} (expected `columns` or `method`)"),
                    ));
                }
            }
            if !body.is_empty() {
                body.parse::<Token![,]>()?;
            }
        }
        Ok(IndexEntry {
            name,
            columns,
            method,
        })
    }
}

/// Validate and lower an `indexes:` block.
///
/// When `fields` is `Some`, every indexed field must be one of them or `id`; `None` defers
/// that check (a schema with traits, whose inherited fields are merged later by codegen).
///
/// # Errors
///
/// Duplicate names, an empty or missing `columns`, an unknown field, function or method,
/// or a trigram index that is not exactly one ascending part.
pub fn lower_indexes(
    config: &IndexesConfig,
    fields: Option<&[String]>,
) -> Result<Vec<ParsedIndex>> {
    let mut out: Vec<ParsedIndex> = Vec::with_capacity(config.entries.len());
    for entry in &config.entries {
        let name = entry.name.to_string();
        if out.iter().any(|i| i.name == name) {
            return Err(syn::Error::new(
                entry.name.span(),
                format!("index `{name}` is declared twice"),
            ));
        }
        let Some(columns) = entry.columns.as_ref().filter(|c| !c.is_empty()) else {
            return Err(syn::Error::new(
                entry.name.span(),
                format!("index `{name}` needs a non-empty `columns: [...]`"),
            ));
        };
        let mut parts = Vec::with_capacity(columns.len());
        for col in columns {
            let field = col.field.to_string();
            if let Some(fields) = fields {
                if field != "id" && !fields.contains(&field) {
                    return Err(syn::Error::new(
                        col.field.span(),
                        format!("index `{name}` names unknown field `{field}`"),
                    ));
                }
            }
            let function = match &col.function {
                None => None,
                Some(f) if f == "lower" || f == "upper" => Some(f.to_string()),
                Some(f) => {
                    return Err(syn::Error::new(
                        f.span(),
                        format!("index function `{f}` is not supported (use `lower` or `upper`)"),
                    ));
                }
            };
            let desc = match &col.order {
                None => false,
                Some(o) if o == "asc" => false,
                Some(o) if o == "desc" => true,
                Some(o) => {
                    return Err(syn::Error::new(
                        o.span(),
                        format!("expected `asc` or `desc` after `{field}`, found `{o}`"),
                    ));
                }
            };
            parts.push(ParsedIndexPart {
                field,
                function,
                desc,
            });
        }
        let trigram = match &entry.method {
            None => false,
            Some(m) if m == "btree" => false,
            Some(m) if m == "trigram" => true,
            Some(m) => {
                return Err(syn::Error::new(
                    m.span(),
                    format!("index method `{m}` is not supported (use `btree` or `trigram`)"),
                ));
            }
        };
        if trigram && (parts.len() != 1 || parts[0].desc) {
            return Err(syn::Error::new(
                entry.name.span(),
                format!("trigram index `{name}` takes exactly one ascending column"),
            ));
        }
        out.push(ParsedIndex {
            name,
            parts,
            trigram,
        });
    }
    Ok(out)
}
