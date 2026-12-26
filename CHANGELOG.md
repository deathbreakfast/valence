# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- SQLite boot sync can now relax `NOT NULL`. When a field turns optional (or a retired
  `NOT NULL` column has no default), `sync_typed_table_sqlite` rebuilds the table in one
  transaction: it copies every row into a new table with the same column order, swaps it in
  and recreates the unique, per-field and declared indexes. Before, sync refused and the
  host could not boot. Turning a nullable column `NOT NULL` is still refused on SQLite.
- Count guards in batches. `WriteOp::RequireCount { table, filter, at_least }` fails the whole
  batch with the new `Error::PreconditionFailed` unless at least `at_least` rows match every
  field in `filter`; `ModelBatch::require_at_least::<M>(filter, n)` queues one. Two batches
  guarding the same rows can't both pass: mem counts under its write lock, SQLite batches now
  open with `BEGIN IMMEDIATE`, and Postgres locks the counted rows `FOR UPDATE` in id order.
  `ModelBatch::delete_now::<M>(id, purpose)` runs `Model::delete_now`'s Delete privacy and
  `Restrict` checks over the deletion graph when queued, deletes and clears the graph's rows
  inside the batch, and unlinks its many-to-many edges after commit. Together they make a
  "last lead can't leave" check atomic. `valence-testkit` gains `run_require_count_contract`
  and `run_require_count_race_contract`. **Breaking for exhaustive matches on `WriteOp` and
  `Error`:** add arms for `RequireCount` and `PreconditionFailed`.
- Guarded rows in `ModelBatch`. Generated models get `batch_update_if(id, data, field,
  expected, batch, purpose)`, which runs `update_if`'s privacy checks when the row is queued
  and adds a `WriteOp::CompareAndMerge`. At commit a stale guard fails the whole batch with
  `Error::Conflict` and nothing is written. mem, SQLite and Postgres apply the new op inside
  their batch. **Breaking for exhaustive matches on `WriteOp`:** add an arm for
  `CompareAndMerge`.
- `DatabaseBackend::compare_and_merge_record` on Postgres (`IS NOT DISTINCT FROM` guard in
  one `UPDATE`, typed tables only, like SQLite), MongoDB (filtered `find_one_and_update`), Redis
  (guard and sparse write in one Lua script), SurrealDB (`UPDATE … WHERE`) and IndraDB (read,
  compare and write under a backend-local lock). `valence-testkit` gains
  `run_compare_and_merge_contract`.
- Keyset paging. `StringPredicate` gains `GreaterThan`, `GreaterThanOrEqual` and
  `LessThanOrEqual`, and `RecordPredicate` gains `GreaterThan` and `LessThan`; on the `id` field
  they compare the bare id. `QueryCore::where_any` adds one `(a AND b) OR (c)` term next to the
  query's other filters (`union_with` ORs whole queries), and `QueryCore::after(field, value,
  last_id, direction)` builds the `(field > x) OR (field = x AND id > y)` cursor from a
  `KeysetValue`. Model and trait query builders get `after_<field>` for integer, string, enum,
  datetime and record fields, plus `where_id`; model builders also get `where_any`.
- `QueryCore::count_values(group_by, ..)` counts readable rows, optionally grouped, with the
  same windowed read and privacy filters as `sum_values`. Model query builders get `count` and
  `count_by`.
- `indexes:` block on `valence_schema!` and `valence_trait_schema!`:
  `name: { columns: [a, lower(b), c desc], method: trigram }`. Implementors inherit a trait's
  indexes through codegen, and the model's own index wins on a name clash. SQLite and Postgres
  typed-table sync create them as `valence_ix_<table>_<name>`. A trigram index is a Postgres
  `pg_trgm` GIN index, created only when the extension is installed and skipped on SQLite. They
  land in the new `Schema::indexes` (`SchemaIndex`). **Breaking for hand-built metadata:** code
  that builds a `Schema` literal now needs `indexes: Vec::new()`.
- `QueryCore::sum_values` and `QueryCore::count_values` run as one `SELECT … GROUP BY` on
  SQLite and Postgres when the table's Read policy can be stated in SQL, instead of loading
  every row in 1,000-row windows. Pushdown applies when every Read rule (the schema's and its
  traits') has a row filter, the read doesn't defer to an edge, the summed and grouped fields
  have no field read policy, and the query has no connection or hop filters. Rows pending
  deletion are summed by id and subtracted. In every other case, and on every other backend,
  rows still load and get checked one by one. Both paths return the same groups in the same
  order.
- `PolicyEvaluator::read_row_filter(actor)` restates a rule as a `RowFilter` (`True`,
  `False`, `OwnedBy { field, user_id }`, `Not`, `And`, `Or`). It returns `None` by default.
  `PrivacyRule` returns a filter for the built-in `PUBLIC_READ`, `AUTHENTICATED`,
  `SYSTEM_ONLY`, `BLOCK_ALL`, `OWNER_BY_USER_FIELD` and `OWNER_BY_ID` rules.
  `PrivacyEvaluator::entity_read_row_filter(schema, actor)` composes a whole Read policy.
  `PrivacyRule` keeps its fields, so hand-written rules still compile; they just keep
  loading rows.
- `OwnershipService::pending_deletion_bare_ids_for_model` lists every pending-deletion id of
  a model in one ownership-table query.
- `personal: true` field attribute in `valence_schema!` and `valence_trait_schema!` marks a field as
  personal data. It lands in `SchemaField::personal`, and `Schema::personal_fields()` lists those
  fields so the Data uses pages can show them. The legacy `gdpr_compliant` key still parses and
  still does nothing. **Breaking for hand-built metadata:** `SchemaField` gained a public field, so
  code that builds a `SchemaField` literal by hand now needs `personal: false`.

### Fixed

- A multi-table trait query now keeps its order inside each table's fetch and asks each table
  for `offset + limit` rows, so an ordered page across tables is correct when it fits in one
  backend window. Before, each table returned up to 1,000 unordered rows, which were merged
  afterwards.

### Security

- `Model::upsert` no longer treats a row the caller can't read as absent. It loads the stored
  row first: if the caller fails its Read policy the upsert returns `Error::Privacy` and never
  takes the create path, and otherwise Update policies run against the stored row as well as
  the new payload. Before, a peer whose create policy passed on their own payload could
  overwrite another user's row by naming its id.
- `defer_to_edge` evaluation no longer switches to `Actor::System` to load the parent row. It
  loads the parent under the viewer's own handle and evaluates the parent's policy as the
  viewer, as before.

### Added

- `RecordPredicate::In(Vec<RecordId>)` filters a record field by a set of ids, and
  `QueryCore::where_id_in` (plus a generated `where_id_in` on every model query builder) does
  the same for the primary key. A known set of rows loads in one query, and read privacy still
  runs on each row. An empty list matches nothing. Every backend gets it: the SQL emitter ORs
  the per-id terms into one group the in-memory row filter already reads, and the SurrealQL
  emitter ORs its record matches.
- `OwnershipService::list_owner_record_ids` pages the `record_id`s an owner holds in one
  model, by ownership status, most recently saved first, with `limit` / `offset` (clamped to
  `MAX_QUERY_LIMIT` / `MAX_QUERY_OFFSET`). It runs one indexed query on the ownership table,
  built like the `owner_data_summary` count query
  (`compiled_query_factory::list_ownership_record_ids_for_schema`), so a caller no longer
  scans every readable row and checks each ownership row.

### Changed

- **Breaking:** `SchemaField` is now `#[non_exhaustive]`, so a new metadata flag no
  longer breaks code that builds one. Replace a struct literal with
  `SchemaField::new(name, field_type)` and the chainable setters (`.primary()`,
  `.nullable()`, `.indexed()`, `.unique()`, `.encrypted()`, `.personal()`,
  `.default_value(..)`, `.fk(..)`, `.policies(..)` and so on). Unset flags default
  to off. `valence_schema!` output uses the constructor.
- `OwnershipService::ensure_active_ownership` stamps `created_at` (unix milliseconds) on
  ownership rows. Rows written before this change have no `created_at` and sort last in
  `list_owner_record_ids` until they are rewritten. A re-save stamps a new `created_at`.

- `InMemoryBackend::define_unique_index` now succeeds and enforces the index: every write path
  (create, update, merge, compare-and-merge, upsert and batches) checks the table's unique fields
  under the table write lock and returns `Error::unique_violation` on a duplicate, so racing
  writes can't both land. Before, it returned `Error::Internal`, and any `unique: true` write
  failed on plain mem.

- `QueryCore::get_record_json` now applies the table's Read policy for the calling actor. A
  row the actor can't read returns `Ok(None)`, fields hidden by their own read policy are left
  out, and a table with no registered schema returns `Error::NotFound`. Framework code that
  authorizes the row itself uses the new `#[doc(hidden)]` `QueryCore::get_stored_record_json`.

### Documented

- The owner rules (`OWNER_BY_ID`, `OWNER_BY_USER_FIELD`, `check_owner_by_field`) never
  match an `Actor::ServiceUser`, since a service user has no user id. Allow a bot with a
  custom rule on `service_name()`; `SYSTEM_ONLY` never admits a service user, and
  `AUTHENTICATED` would also open the records to every signed-in user.

### Fixed

- Record ids that SurrealDB 3 quotes in backticks (hyphenated UUIDs, for one) now come back bare
  from `extract_id_from_record_display`, `row_json::thing_to_id_only`
  (so rows read from Surreal carry the bare id) and the Surreal backend's id helpers. Before, the backticks stayed in the id and the next lookup by it found nothing.

- A bare `Model::update` (or an existing-row `upsert`) by a caller who can't read an optional
  field no longer nulls it. Fields hidden from the caller on the stored row and left unset in
  the payload are dropped from the write, which then merges; a hidden field the payload does
  set is still written. Only required read-hidable fields were protected before.

- The in-memory row filter (mem, redis, mongodb, indradb and hybrid backends) now reads
  `LIKE` / `NOT LIKE ... ESCAPE '<c>'` and `IS [NOT] NULL`. Contains, StartsWith and EndsWith
  queries and `where_<field>_is_none()` returned no rows there. `LIKE` honours the escape for
  `%`, `_` and itself and ignores ASCII case, as SQLite does.
- The in-memory row filter's `ORDER BY` (used by the mem, redis, mongodb, indradb and hybrid
  backends) now sorts on every key with its own ASC/DESC, compares numbers numerically
  instead of skipping them, and reads `START n` as an offset.
- Field-level `update` policies are now enforced. `Model::update`, `upsert` and
  `get_mutable().commit()` deny a write that changes a field whose update policy rejects the
  actor (`PrivacyEvaluator::check_field_update_access`). Previously only the table's update
  policy ran, so a field declared `SYSTEM_ONLY` could be rewritten by any actor allowed to
  update the row.

### Changed

- The boot notice for schema TTL on Deferred backends (SQLite, Postgres, in-memory, Surreal)
  is now logged at `info` instead of `warn`. These backends already get the expire-at index;
  the notice only reminds the host to register `valence_platform::ttl_sweep`. Backends with
  no TTL path still warn. The once-per-table emit counter and metric are unchanged.

### Added

- `Error::is_hidden_conflict()` matches the error a `unique: true` write gets when the clashing
  row is one the caller can't read (`Error::conflict()`). Callers no longer need to compare its
  message.

- `ModelBatch` and the generated `batch_create` / `batch_update` methods write several model
  rows all-or-nothing under the session actor. Each row passes the same privacy,
  required-field and unique checks as `Model::create` / `Model::update` when it's queued, and
  ownership and side effects run after the batch commits. It needs a backend with
  `apply_batch` (mem, SQLite and Postgres).
- Compare-and-set updates: generated `update_if(id, data, field, expected, ..)` writes only
  while the stored `field` still equals `expected` and returns the new `Error::Conflict`
  otherwise. It sits on the new `DatabaseBackend::compare_and_merge_record`, implemented for
  mem, SQLite (one `UPDATE ... WHERE`) and hybrid; other backends return `Error::Internal`.
- `QueryCore::sum_values(field, group_by, ...)` sums an integer or currency field over every
  row the actor can read, optionally grouped by another field. It pages through the query in
  1,000-row windows, so the total isn't capped at one window, and each row passes the same
  read privacy as `execute`. Generated query builders get `sum_<field>()` and
  `sum_<field>_by(group_field)` for integer and currency fields. Mixed currencies in one
  group, non-numeric values and `i64` overflow return `Error::Validation`.
- SQLite and Postgres implement `apply_batch` in one native transaction and report
  `supports_transactions`. The typed-table write helpers in `valence-backend-sql` take a
  connection (`&mut SqliteConnection` / `&mut PgConnection`) instead of a pool, so every
  op in a batch runs on the transaction. Layout DDL a batch needs rolls back with it.
- `ValenceBuilder::extension` and `Valence::extension` give each `Valence` a typed slot for
  host ports that privacy evaluators consult. A host can keep something like a bot gate on
  the handle instead of in a process-global, and two runtimes in one process no longer share
  it. `with_actor` and `with_owner_override` keep the slot.
- `edge_policy: SourceUpdateTargetRead` on `ManyToMany` connections in `valence_schema!`.
  On an edge that sets it, `Valence::relate_edge` and `unrelate_edge` (and the generated
  `relate_to_*` / `unrelate_from_*`) load both rows and refuse the write unless the actor
  passes the source schema's Update policy and the target schema's Read policy: a missing
  row is `Error::NotFound`, a denial is `Error::Privacy`, and nothing is written. Edges
  without it still write raw, and deletion's edge cleanup stays unchecked. The attribute on
  any other cardinality is a compile error. `SchemaConnection` gains `edge_policy`, so code
  that builds it with a struct literal must add the field (`None`).
- `spectra_export: { cadence, job_name?, target_table? }` in `valence_schema!`. The block opts a
  table in to periodic Spectra export. `cadence` is `Hourly`, `ThreeHours`, `SixHours`,
  `TwelveHours`, `Daily` or `Weekly`; cron strings are rejected because the schedule is
  platform-owned (`PartitionExportCadence::cron`). `job_name` defaults to
  `{table}_{cadence}_export` and `target_table` to `{table}_export`. The resolved config is
  `Schema::partition_export`; the core name is neutral because `valence-core` keeps Spectra
  out of its source. Code that builds a `Schema` with a struct literal must add the field
  (`None`). Valence only records the opt-in; Chronon registration and the export executor
  live in other crates.
- The in-memory backend now evaluates ManyToMany semi-joins, so `where_*_has_results` and
  `where_connection_contains_many_to_many` filter against the backend's own edge store
  instead of being ignored. A semi-join it cannot cut out of the WHERE clause (inside an `OR`
  group) returns an error.
- `DatabaseBackend::apply_batch` and `Valence::apply_batch` apply several writes (`WriteOp`:
  create, update, merge, upsert, delete) as one all-or-nothing unit on a single backend.
  `BackendCapabilities` gains `supports_transactions`; the in-memory backend implements it and
  every other adapter keeps the default "unsupported" error. Batches that span backends are
  rejected. The batch is a raw write: it skips model privacy policies and side effects.
- `valence_core::data_migration`: a `DataMigration` trait and a `MigrationRunner` that
  applies data rewrites in version order. Before anything runs, the runner refuses user
  and anonymous actors, requires a `MigrationApproval` (approver and reason), and requires
  `acknowledge_sensitive(id)` for each migration that touches sensitive data. Each run
  writes an audit row to the append-only `valence_data_migrations` table (actor, approver,
  reason, times, rows touched, outcome); failed runs get their own row with credentials
  redacted, or with only the error kind when the migration touches sensitive data. Run one
  runner per deployment at a time. Applied migrations are skipped on later runs, and an applied migration whose
  version or description changed stops the run. `dry_run(true)` runs the gates and
  `apply` without writing the ledger.
- `TableTransfer` (in `valence_core::backend`) copies a set of tables, then the edges that
  start in them, from one backend to another: SQLite to Postgres is the case it was built
  for. Row ids, history rows and edge identity come across unchanged, along with each
  table's layout and schema version stamp. It pages through `scan_table` / `scan_edges` and
  writes with `upsert_record` / `relate_edge`, so a run that fails partway leaves a
  `TransferCheckpoint` to resume from. `EdgeRow` now derives `Serialize` / `Deserialize`.
  `valence-testkit` gains `run_transfer_contract` and `run_transfer_resume_contract`.
- `valence-testkit` gains `run_platform_transfer_contract`, which transfers a platform-shaped
  set (identity, fleet, workers, placement, permissions, and sealed secrets with a
  hash-chained audit log) and checks row counts, rows, schema stamps, cross-family edges and
  the audit chain per family.
  SQLite-to-SQLite and SQLite-to-Postgres integration tests run it.
- `retired_fields: ["old"]` in `valence_schema!` (and `Schema::retired_fields`). A product
  can now remove a field whose column still exists: SQLite and Postgres boot sync keeps the
  column instead of refusing to start, typed reads leave it out, and new rows leave it NULL.
  A `NOT NULL` retired column without a default is relaxed on Postgres and refused on
  SQLite. Columns that are missing from the schema and not listed still fail sync as
  before. `Schema` gains `retired_fields` and `StorageLayout` gains `retired`, so code that
  builds either with a struct literal must add the field (`Vec::new()`).
- `QueryCore::execute_with_stats` and generated `fetch_with_stats` return a `QueryStats`
  whose `fetched` is the number of rows the backend returned for the window, before read
  privacy. Page until `fetched < limit` to tell the end of a table from a window privacy
  hid. It is not for display, and is an upper bound for trait-union queries.
- `DatabaseBackend::scan_table` and `scan_edges`: keyset-paged enumeration of a table's
  rows and of all edges, implemented for SQLite and Postgres (other engines return an
  unsupported error by default). `EdgeRow` is the edge row and cursor type.
- `DatabaseBackend::define_index(table, fields)` declares a non-unique lookup index. The
  default does nothing. The mem backend keeps a real equality index for it, and SQLite,
  Postgres and Surreal create one (adding the columns first on a table with no registry
  layout). Wrapping backends should forward it.
- `indexed: true` on a schema or trait field asks the backend for a lookup index on it.
  SQL backends create it with the typed table (bump the schema `version` so boot sync adds
  it to existing tables), and the mem backend indexes `indexed` and `unique` fields when
  boot sync runs.
- `Actor::is_service_user()` and `Actor::service_name()`. `RejectExternalSystemActor` is
  renamed to `RejectExternalPrivilegedActor` (old name kept as a deprecated alias).
  Behavior change: the `AUTHENTICATED` privacy rule now allows `Actor::ServiceUser`
  as well as `Actor::User` and `Actor::System` — a service user is authenticated by
  definition; exclude it by writing a custom rule whose check is `viewer.is_user()`
  on its own instead of reusing `AUTHENTICATED`.

### Changed

- The `valence_error_log` and `valence_slow_op` event payloads now carry the table name as
  `table_name` instead of `table`. Spectra's schema macro generates its own `table` field,
  which kept these events from being registered. Readers of the old key must switch.
- **Storage contract:** `FieldType::DateTime` is now persisted as UTC unix **milliseconds**
  (was whole seconds), so rows and `updated_at` stamps written in the same second keep
  their order. Reads accept both: an integer with magnitude below 1e11 is treated as legacy
  seconds and anything larger as milliseconds (so an instant before March 1973 written in
  milliseconds reads back as seconds); RFC3339 strings still parse. `DateTimePredicate`
  filters now compare against milliseconds, so a legacy seconds row mis-orders in
  predicates until it is rewritten. Nothing rewrites old rows automatically.

### Fixed

- `valence_codegen::build()` and `generate_models` now return an error when a schema or
  trait file fails codegen, naming the file. They used to print a `cargo:warning` (which
  Cargo hides for git dependencies) and skip the model, so consumers only saw an
  unresolved import.
- A rule in a field `read` policy that is not a sync `PrivacyRule` (for example an async
  `PolicyEvaluator`) now fails the build. Codegen emits a per-rule assertion named after the
  table, field and bucket; before, such a schema compiled and every read of the field failed.
- The pending-deletion check that every query now runs no longer scans the whole
  `valence_data_ownership` table. On the mem backend each check copied every ownership row
  and filtered them, so list reads slowed down as data grew (a one-server Playwright run
  went from about 1 s to over a minute per test). Ownership now defines an index on
  `(valence_model, status)` on each backend the first time it reads ownership rows.
  `ensure_lookup_indexes` uses the same index instead of SurrealQL that only Surreal
  accepted.
- Queued `Model::delete` and `queue_delete_entity` now check for a registered deletion
  dispatcher before marking the row `pending_deletion`. A host without one gets the error
  with the row still visible, instead of a hidden row nothing will purge. The check is
  exposed as `deletion::require_deletion_dispatcher`.
- Generated `relate_to_*` / `unrelate_from_*` (and the `_record` trait-target variants) wrote
  edges with no privacy check, so any code holding a user or bot `Valence` could add or drop
  a membership or grant edge. They now run the stored source record's update privacy first (not the caller's copy).
  Behavior change: a non-System actor that fails the source schema's update policy (or whose
  schema has none) gets `Error::Privacy`. `Valence::relate_edge` / `unrelate_edge` stay raw.
- The document-row filter shared by the mem, IndraDB, Redis, MongoDB and hybrid backends
  flattened `(a = $x) AND (b = $y)` into one `OR`. A query filtering two record fields at
  once (a team and a user, say) returned every row matching either field, so a lookup for a
  user who is not on a team could return another member's edge. Every `AND` group must now
  match, and a term the filter cannot read excludes the row.

### Added

- `uf-valence-data-use-scan` purpose lint bans six more migration template sentences
  under `BAN_TEMPLATE` and adds `HEDGE` for "not necessarily" and "unless that feature".
  New `valence-purpose-lint` binary, `lint_tree` and `HitSummary` count hits per file.
  `GapCode` is now `#[non_exhaustive]`; matches on it need a wildcard arm.
  Behavior change: purposes that carry any of the eight template phrases or the two
  hedges now fail `lint_purpose` and `lint_scan_hits`, so a downstream test or CI gate
  on this crate goes red until those `use_!` purposes are rewritten from the code.

- Purpose quality lint in `uf-valence-data-use-scan` (`lint_purpose`, tier-aware gap
  codes, inventory helpers) so migration template purposes cannot re-land unnoticed.
  Fleet call-site `use_!` strings rewritten toward stranger-readable trust narratives
  (bold key terms; honest display vs internal use).

- Declared data-use transparency: Model / trait / `QueryCore` entry points require
  `use_!(…)` purpose markdown (file/line captured for the catalog). There is no
  purpose-free public overload. Schema/trait `repository:` is required for View source
  links. `uf-valence-data-use-scan` builds the snapshot consumed by valence-uf-app Data
  uses / Unscoped uses UI.

### Breaking

- Model / trait / `QueryCore` / connection / Unscoped free-function entry points take a
  required `DataUsePurpose` (`use_!(…)`) under the primary method names (`get`, `create`,
  `query`, …). Purpose-free public overloads are removed.

### Fixed

- SQLite in-memory backends (`:memory:`, `mode=memory`) no longer lose their data when
  the pool replaces its connection after a cancelled query, idle timeout, or max
  lifetime. The backend holds one extra connection open so SQLite keeps the database,
  and each bare `:memory:` backend gets its own uniquely named database.
- SQL / mem filters for Currency subfields (`where_{field}_code` /
  `where_{field}_minor`): dotted paths emit `json_extract` (Postgres rewrite +
  integer cast for `amount_minor`); mem row-filter parses typed-column extracts
  and AND-conjunct LHS segments.
- Catalog scenarios `query-filter-currency` / `query-filter-currency-miss`.

### Added

- Crate-root Features + guides for **Currency fields** and **DateTime unix
  storage** (typed money cell + UTC unix seconds persistence).

### Breaking

- SQL adapters store schema fields as real columns (SQLite/Postgres). The old
  `(id, body)` JSON document layout is gone. Recreate SQLite files / wipe wire
  Postgres schemas after upgrade (`DROP SCHEMA public CASCADE` on campaign hosts).
- Redis records use Hash fields per column (not one JSON STRING). Flush Redis
  before re-running campaigns.
- IndraDB stores one vertex property per field (not a single `body` property).
- Surreal schema-backed tables use `SCHEMAFULL` + `DEFINE FIELD` via
  `ensure_typed_table` / `sync_typed_table`.
- Schema layout alters for registered models are **boot-gated** by DSL
  `Schema.version` vs `valence_schema_meta` stamps. Hosts must call
  `Valence::sync_typed_tables_from_registry` at startup. Bump `version` when
  fields change; steady-state writes no longer run catalog inspect every time.

### Added

- `valence_core::storage_layout` — `StorageLayout` from schema metadata, dialect
  DDL export (`to_ddl`), inspect / ensure / additive sync on `DatabaseBackend`.
- `Valence::ensure_typed_tables_from_registry` /
  `sync_typed_tables_from_registry` (version-gated skip when stamp matches).
- `SafeTweak` layout ops (Postgres nullability / DEFAULT); SQLite nullability
  change refused.
- `valence_schema_meta` stamp table + `read_schema_version` /
  `write_schema_version` on SQL backends.
- Generated `{Model}Schema::storage_layout()` beside `full()` / `metadata()`.

## [0.1.1] - 2026-07-19

This release prepares Valence for its first public publication under:

https://github.com/unified-field-dev/valence

### Highlights

- Publishable crates renamed to the free crates.io namespace `uf-*` (for example `uf-valence`, `uf-valence-core`) while keeping Rust import paths (`valence`, `valence_core`, …)
- Normalized repository metadata across workspace crates
- Corrected public documentation links and ownership references
- Added public community-health files and security policy
- Hardened GitHub Actions workflows (pinned actions, least-privilege permissions, package dry-run)
- Dependabot and CodeQL deferred until the repository is public / more mature
- Clarified publication intent for internal-only test and bench crates (`valence-testkit` is not published)
- Tightened hop-query test skips into an explicit capability matrix

### Notes

- `valence-testkit`, `valence-e2e`, and `valence-bench` are internal support crates and are not part of the public crates.io surface
- Wire-backend examples still require live service URLs
- Cross-backend transaction semantics remain unsupported
- Some advanced hop-query behavior remains pre-1.0; unsupported combinations are skipped explicitly rather than soft-passing

### Migration

Replace Cargo dependency names when consuming from git or crates.io:

```toml
uf-valence = { git = "https://github.com/unified-field-dev/valence", package = "uf-valence", features = ["mem"] }
```

Rust code continues to use `use valence::…` (crate `[lib] name` is unchanged).
