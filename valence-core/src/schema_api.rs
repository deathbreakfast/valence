//! Structured schema metadata produced by the Valence DSL.

use crate::evaluator::DatabaseEvaluator;
use crate::owner_ref::OwnershipConfig;
use crate::partition_export::PartitionExportConfig;
use crate::privacy::PolicyEvaluator;
use crate::ttl::SchemaTtlPolicy;
use serde::{Deserialize, Serialize};

/// One policy rule reference stored in schema metadata.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SchemaPolicyRule {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip, default)]
    pub evaluator: Option<&'static dyn PolicyEvaluator>,
}

/// Policy rule buckets for a single CRUD operation.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SchemaPolicyRules {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub always_allow: Vec<SchemaPolicyRule>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allow: Vec<SchemaPolicyRule>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub block: Vec<SchemaPolicyRule>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub always_block: Vec<SchemaPolicyRule>,
    /// When set on a **read** policy, entity read may inherit the named edge parent's Read
    /// after rule buckets do not allow (defer-to-edge evaluation in PrivacyEvaluator).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub defer_to_edge: Option<String>,
}

/// Full entity-level policy declaration for the schema.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SchemaPolicies {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read: Option<SchemaPolicyRules>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub create: Option<SchemaPolicyRules>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub update: Option<SchemaPolicyRules>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delete: Option<SchemaPolicyRules>,
}

/// Top-level privacy summary for a schema.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SchemaPrivacy {
    pub read: String,
    pub write: String,
}

/// Normalized foreign-key/reference metadata for a field.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ForeignKeyRef {
    pub ref_table: String,
    pub field: String,
}

/// Expanded metadata for one field declared in `fields: [...]`.
///
/// The struct is `#[non_exhaustive]`, so a new metadata flag is not a breaking
/// change. Build one with [`SchemaField::new`] and the chainable setters, which
/// leave every flag you don't set at its default.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct SchemaField {
    pub name: String,
    pub field_type: String,
    pub primary: bool,
    pub nullable: bool,
    pub indexed: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub unique: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fk: Option<ForeignKeyRef>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub validations: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub policies: Option<SchemaPolicies>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub encrypted: bool,
    /// Holds personal data about a person (`personal: true` in the schema DSL).
    #[serde(default, skip_serializing_if = "is_false")]
    pub personal: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub enum_variants: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enum_type: Option<String>,
    /// Explicit model path from `Record(…).target(…)` (connection / query hops).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_path: Option<String>,
}

impl SchemaField {
    /// A field with every flag off and no default, key, policy or validation.
    #[must_use]
    pub fn new(name: impl Into<String>, field_type: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            field_type: field_type.into(),
            primary: false,
            nullable: false,
            indexed: false,
            unique: false,
            default: None,
            fk: None,
            validations: Vec::new(),
            policies: None,
            encrypted: false,
            personal: false,
            enum_variants: Vec::new(),
            enum_type: None,
            model_path: None,
        }
    }

    /// Marks the field as the primary key.
    #[must_use]
    pub fn primary(mut self) -> Self {
        self.primary = true;
        self
    }

    /// Marks the field as nullable.
    #[must_use]
    pub fn nullable(mut self) -> Self {
        self.nullable = true;
        self
    }

    /// Marks the field as indexed.
    #[must_use]
    pub fn indexed(mut self) -> Self {
        self.indexed = true;
        self
    }

    /// Marks the field as unique.
    #[must_use]
    pub fn unique(mut self) -> Self {
        self.unique = true;
        self
    }

    /// Marks the field as encrypted at rest.
    #[must_use]
    pub fn encrypted(mut self) -> Self {
        self.encrypted = true;
        self
    }

    /// Marks the field as holding personal data about a person.
    #[must_use]
    pub fn personal(mut self) -> Self {
        self.personal = true;
        self
    }

    /// Sets the default value expression.
    #[must_use]
    pub fn default_value(mut self, default: impl Into<String>) -> Self {
        self.default = Some(default.into());
        self
    }

    /// Sets the foreign-key reference.
    #[must_use]
    pub fn fk(mut self, fk: ForeignKeyRef) -> Self {
        self.fk = Some(fk);
        self
    }

    /// Sets the validation rule names.
    #[must_use]
    pub fn validations(mut self, validations: Vec<String>) -> Self {
        self.validations = validations;
        self
    }

    /// Sets the field-level policies.
    #[must_use]
    pub fn policies(mut self, policies: SchemaPolicies) -> Self {
        self.policies = Some(policies);
        self
    }

    /// Sets the enum variant names.
    #[must_use]
    pub fn enum_variants(mut self, variants: Vec<String>) -> Self {
        self.enum_variants = variants;
        self
    }

    /// Sets the enum type name.
    #[must_use]
    pub fn enum_type(mut self, enum_type: impl Into<String>) -> Self {
        self.enum_type = Some(enum_type.into());
        self
    }

    /// Sets the explicit model path for connection and query hops.
    #[must_use]
    pub fn model_path(mut self, model_path: impl Into<String>) -> Self {
        self.model_path = Some(model_path.into());
        self
    }

    /// True when the field has its own `read` policy that can deny a viewer, so
    /// some viewers get the row without it
    /// ([`PrivacyEvaluator::filter_entity_fields`](crate::privacy::PrivacyEvaluator::filter_entity_fields)
    /// leaves it out). A read policy that allows `PUBLIC_READ` and blocks nothing
    /// never hides the field.
    #[must_use]
    pub fn read_hidable(&self) -> bool {
        let Some(read) = self.policies.as_ref().and_then(|p| p.read.as_ref()) else {
            return false;
        };
        let public = |r: &SchemaPolicyRule| {
            r.name == "public_read" || r.name.rsplit("::").next() == Some("PUBLIC_READ")
        };
        let never_denies = read.block.is_empty()
            && read.always_block.is_empty()
            && (read.allow.iter().any(public) || read.always_allow.iter().any(public));
        !never_denies
    }

    /// True when generated models store this field as `Option`: it is nullable, or
    /// it is [read-hidable](Self::read_hidable) and may be absent for this viewer.
    /// A required read-hidable field is still required on create.
    #[must_use]
    pub fn stored_optional(&self) -> bool {
        self.nullable || self.read_hidable()
    }
}

/// The first of `fields` that `record` leaves out or sets to `null`.
///
/// Generated models call this with their required read-hidable fields before a
/// write. A model read by a viewer who can't see such a field holds `None` for
/// it, and writing that `None` would erase the stored value.
#[must_use]
pub fn first_unset_field<'a>(record: &serde_json::Value, fields: &[&'a str]) -> Option<&'a str> {
    fields
        .iter()
        .copied()
        .find(|f| record.get(*f).is_none_or(serde_json::Value::is_null))
}

/// Removes each of `hidden` that `record` leaves out or sets to `null`, and returns
/// whether it removed any.
///
/// `hidden` lists the fields the writing viewer can't read on the stored row. A
/// model loaded by that viewer holds `None` for them, so writing the record as-is
/// would erase the stored values. Generated updates call this and merge instead of
/// replacing when it returns `true`. A hidden field the record does set is kept,
/// because the caller is writing it on purpose.
pub fn drop_unset_hidden_fields(record: &mut serde_json::Value, hidden: &[String]) -> bool {
    let Some(obj) = record.as_object_mut() else {
        return false;
    };
    let mut dropped = false;
    for field in hidden {
        if obj.get(field).is_some_and(|v| !v.is_null()) {
            continue;
        }
        obj.remove(field);
        dropped = true;
    }
    dropped
}

/// Edge/relationship definition retained for older schema shapes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SchemaEdge {
    pub from_field: String,
    pub to_table: String,
    pub label: String,
}

/// Connection/relationship definition from schema DSL.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SchemaConnection {
    pub name: String,
    pub from_table: String,
    pub from_field: String,
    pub to_table: String,
    pub cardinality: String,
    pub required: bool,
    pub on_delete: String,
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reverse_field: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub edge_table: Option<String>,
    /// Privacy rule for relate/unrelate on a ManyToMany edge (DSL `edge_policy:`).
    ///
    /// `None` keeps the raw edge write. The only rule is
    /// [`SchemaConnection::EDGE_POLICY_SOURCE_UPDATE_TARGET_READ`]; see
    /// [`crate::Valence::relate_edge`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edge_policy: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_trait: Option<String>,
}

impl SchemaConnection {
    /// `edge_policy: SourceUpdateTargetRead`: a relate or unrelate needs Update on the
    /// source row and Read on the target row.
    pub const EDGE_POLICY_SOURCE_UPDATE_TARGET_READ: &'static str = "SourceUpdateTargetRead";
}

impl From<SchemaEdge> for SchemaConnection {
    fn from(edge: SchemaEdge) -> Self {
        let label = edge.label.clone();
        Self {
            name: edge.from_field.clone(),
            from_table: String::new(),
            from_field: edge.from_field,
            to_table: edge.to_table,
            cardinality: "HasOne".to_string(),
            required: true,
            on_delete: "Cascade".to_string(),
            label,
            model_path: None,
            reverse_field: None,
            edge_table: None,
            edge_policy: None,
            target_trait: None,
        }
    }
}

/// Schema metadata summary block.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SchemaMeta {
    pub retention: String,
    pub row_count: u64,
    pub owner: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Canonical Git repository URL for View source links (required in DSL).
    pub repository: String,
}

/// Complete runtime schema produced from `valence_schema!`.
#[derive(Debug, Clone, Serialize)]
pub struct Schema {
    pub name: String,
    pub version: String,
    pub databases: Vec<String>,
    #[serde(skip)]
    pub database_evaluator: &'static dyn DatabaseEvaluator,
    pub privacy: SchemaPrivacy,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub policies: Option<SchemaPolicies>,
    pub fields: Vec<SchemaField>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub edges: Vec<SchemaEdge>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub connections: Vec<SchemaConnection>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub side_effects: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub iters: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub composite_key: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub traits: Vec<String>,
    /// Fields removed from the schema whose columns stay in storage.
    ///
    /// Boot sync accepts these live columns instead of refusing them, runs no DDL for
    /// them, and typed reads leave them out. Set from `retired_fields: ["old"]`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub retired_fields: Vec<String>,
    /// Table indexes from the `indexes:` block, including those inherited from traits.
    ///
    /// SQL typed-table sync creates them; see [`SchemaIndex`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub indexes: Vec<SchemaIndex>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ttl: Option<SchemaTtlPolicy>,
    /// Export opt-in from the schema export block; presence enables periodic partition export.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partition_export: Option<PartitionExportConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ownership: Option<OwnershipConfig>,
    pub meta: SchemaMeta,
}

/// One declared table index (`indexes:` in `valence_schema!` / `valence_trait_schema!`).
///
/// SQLite and Postgres typed tables create it as
/// `valence_ix_<table>_<name>` with `CREATE INDEX IF NOT EXISTS`; rename an index to change its
/// columns. Other backends ignore it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchemaIndex {
    /// Index name, unique within the table; the database name is `valence_ix_<table>_<name>`.
    pub name: String,
    /// Indexed columns and expressions, in order.
    pub parts: Vec<IndexPart>,
    /// Index method.
    #[serde(default)]
    pub method: IndexMethod,
}

/// One column or expression of a [`SchemaIndex`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexPart {
    /// Field the part reads.
    pub field: String,
    /// Function applied to the field, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub function: Option<IndexFunction>,
    /// Descending order.
    #[serde(default, skip_serializing_if = "is_false")]
    pub desc: bool,
}

/// Function an [`IndexPart`] applies to its field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IndexFunction {
    /// `lower(field)`, for case-insensitive lookups and sorts.
    Lower,
    /// `upper(field)`.
    Upper,
}

impl IndexFunction {
    /// SQL function name.
    #[must_use]
    pub const fn sql_name(self) -> &'static str {
        match self {
            Self::Lower => "lower",
            Self::Upper => "upper",
        }
    }
}

/// How a [`SchemaIndex`] is built.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IndexMethod {
    /// Ordinary B-tree index.
    #[default]
    BTree,
    /// Postgres `pg_trgm` GIN index for substring search on one text part. Created only
    /// when the `pg_trgm` extension is installed; skipped on SQLite.
    Trigram,
}

impl Schema {
    /// Fields marked `personal: true`, in declaration order, for the Data uses pages.
    pub fn personal_fields(&self) -> impl Iterator<Item = &SchemaField> {
        self.fields.iter().filter(|f| f.personal)
    }
}

#[allow(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's `skip_serializing_if` callback signature passes field values by reference"
)]
fn is_false(value: &bool) -> bool {
    !*value
}

#[cfg(test)]
mod personal_tests {
    use super::SchemaField;

    fn field(personal: bool) -> SchemaField {
        serde_json::from_value(serde_json::json!({
            "name": "email", "field_type": "string", "primary": false,
            "nullable": false, "indexed": false, "personal": personal,
        }))
        .expect("field json")
    }

    #[test]
    fn personal_serializes_only_when_set() {
        let on = serde_json::to_value(field(true)).expect("to json");
        assert_eq!(on["personal"], true);
        let off = serde_json::to_value(field(false)).expect("to json");
        assert!(off.get("personal").is_none());
    }

    #[test]
    fn personal_defaults_to_false_when_absent() {
        let f: SchemaField = serde_json::from_value(serde_json::json!({
            "name": "id", "field_type": "string", "primary": true,
            "nullable": false, "indexed": false,
        }))
        .expect("field json");
        assert!(!f.personal);
    }
}

#[cfg(test)]
mod constructor_tests {
    use super::{ForeignKeyRef, SchemaField};

    #[test]
    fn new_leaves_every_flag_at_its_default() {
        let f = SchemaField::new("email", "string");
        assert_eq!(
            (f.name.as_str(), f.field_type.as_str()),
            ("email", "string")
        );
        assert!(!(f.primary || f.nullable || f.indexed || f.unique || f.encrypted || f.personal));
        assert!(f.default.is_none() && f.fk.is_none() && f.policies.is_none());
        assert!(f.validations.is_empty() && f.enum_variants.is_empty());
        assert!(f.enum_type.is_none() && f.model_path.is_none());
    }

    #[test]
    fn setters_set_only_their_field() {
        let f = SchemaField::new("owner", "Record(users)")
            .primary()
            .nullable()
            .indexed()
            .unique()
            .encrypted()
            .personal()
            .default_value("x")
            .fk(ForeignKeyRef {
                ref_table: "users".to_string(),
                field: "id".to_string(),
            })
            .validations(vec!["email".to_string()])
            .model_path("crate::User");
        assert!(f.primary && f.nullable && f.indexed && f.unique && f.encrypted && f.personal);
        assert_eq!(f.default.as_deref(), Some("x"));
        assert_eq!(f.fk.map(|r| r.ref_table), Some("users".to_string()));
        assert_eq!(f.validations, vec!["email".to_string()]);
        assert_eq!(f.model_path.as_deref(), Some("crate::User"));
    }
}
