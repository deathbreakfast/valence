//! **Valence** is a schema-driven ORM for Rust: declare typed tables with
//! [`valence_schema!`], generate [`Model`] CRUD at build time, and wire storage through
//! [`Valence::builder`] without locking into one database.
//!
//! *Typed schemas and models with composable storage adapters.*
//!
//! # Features
//!
//! - **Schema DSL** — fields, connections, policies, ownership, TTL, and trait mixins
//!   ([`valence_schema!`], [`valence_trait_schema!`])
//! - **Table TTL** — declare `ttl: { seconds }` on a schema; call [`Valence::ensure_ttl_for_all`]
//!   once at boot ([`ttl`] module: native Redis/Mongo, Deferred stamp + notice otherwise)
//! - **Build-time codegen** — typed models from host `schemas/` via `valence-codegen`
//! - **Composable backends** — in-memory, SQLite, IndraDB, SurrealDB, Postgres, MongoDB, Redis
//! - **Multi-backend routing** — one [`DatabaseRouter`]; each schema picks a backend with
//!   `database:` / [`DatabaseFromEngine`]
//! - **Host ports** — secrets, actor identity, endpoints, and telemetry injected at boot
//! - **Privacy-aware CRUD** — policy and ownership hooks on generated [`Model`] paths; field
//!   privacy via [`PrivacyEvaluator::filter_entity_fields`] on `Model::get` and query rows
//! - **Defer-to-edge read privacy** — satellite tables (for example audit history) set
//!   `read: { defer_to_edge: "source" }` so Read inherits the parent record's Read policy,
//!   with recursive evaluation and a cycle/depth guard ([`DEFER_TO_EDGE_MAX_DEPTH`]).
//!   [Get started](#defer-to-edge-read-privacy).
//! - **Queued delete** — `Model::delete` authorizes **Delete** on every **CascadeDelete** DAG node
//!   ([`check_dag_delete_privacy`]) before queueing; Read is not required. `SetNull` / `RemoveEdge`
//!   clear under the requester via deletion-scoped `merge_record` / `unrelate_edge`. Host workers
//!   restore the deleting actor and run schema `side_effects` on physical CascadeDelete.
//!   [Get started](#choose-a-deletion-mode).
//! - **Delete now** — [`Model::delete_now`] / [`delete_entity_now`] run the same DAG authorize +
//!   apply path in the current future for bounded workloads. A root already marked
//!   `pending_deletion` returns [`Error::PendingDeletion`]. Prefer queued delete for large graphs.
//!   [Get started](#delete-now).
//! - **Currency fields** — Money as ISO [`CurrencyCode`] plus signed minor units in one cell,
//!   with typed query helpers for code and amount. [Get started](#currency-fields).
//! - **DateTime unix storage** — Timestamps stay `chrono::DateTime<Utc>` in Rust while
//!   persistence uses UTC unix milliseconds (legacy seconds still read) and [`DateTimePredicate`] filters.
//!   [Get started](#datetime-unix-storage).
//! - **Query privacy** — [`QueryCore::execute`] / `Model::query` post-filter rows by entity read
//!   policy and field policies
//! - **Default-deny policies** — schemas without entity `policies:` deny non-System actors
//! - **Query paging clamps** — [`MAX_QUERY_LIMIT`] / [`MAX_QUERY_OFFSET`] on [`QueryCore`]
//! - **Dual-key privacy bypass** — bench/test only: `VALENCE_PRIVACY_BYPASS` +
//!   `VALENCE_PRIVACY_BYPASS_FORCE_ON` (never in production; see repository `SECURITY.md`)
//! - **Actor JSON policy** — optional [`RejectExternalPrivilegedActor`] on factory builds
//! - **Declared data uses** — Pairs purpose-required Model / trait / [`QueryCore`] methods with
//!   [`use_!`] so purpose markdown is catalogued for valence-uf-app Data uses surfaces.
//!   Every schema and trait requires a `repository:` URL for View source links.
//!   [Get started](#declare-a-data-use).
//! - **Deployment data-use catalog** — The host build script generates every declared use in
//!   the deployment, including workers that run outside the server process, and
//!   [`DataUseCatalog::install`] makes that list the one valence-uf-app reads.
//!   [Get started](#install-the-data-use-catalog-at-boot).
//!
//! Enable backends with Cargo features (`mem` is the default). The crate `README.md` lists every
//! feature flag and environment variable. See repository [`SECURITY.md`](https://github.com/unified-field-dev/valence/blob/main/SECURITY.md)
//! for integrator wiring.
//!
//! # Declare a data use
//!
//! Declared data uses pair purpose-required Model / trait / [`QueryCore`] methods with
//! [`use_!`] purpose markdown so operators can read why code touched a table on
//! valence-uf-app Data uses surfaces. Prefer this path whenever product or service
//! code reads or writes Valence data; hosts scan call sites at build time.
//!
//! ## Prerequisites
//!
//! - A generated or macro [`Model`] (or trait query / [`QueryCore`]) that takes a `DataUsePurpose` (pass `use_!(...)`).
//! - Every schema and trait declares `repository:` as the Git HTTPS root (required for
//!   View source links in the ops UI).
//! - Optional: a host catalog installed at boot when you want these uses listed in
//!   valence-uf-app ([Install the data-use catalog at boot](#install-the-data-use-catalog-at-boot)).
//!
//! ## Call with purpose
//!
//! Op and target are inferred from the method (`get` → Read + Schema;
//! `NamedQueryAll::query` → Trait; `QueryCore::execute` → Unscoped).
//!
//! ```rust,ignore
//! use valence::{use_, FieldType, Model, valence_schema};
//!
//! valence_schema! {
//!     User {
//!         repository: "https://github.com/unified-field-dev/valence",
//!         table: "user",
//!         version: "0.1.0",
//!         repository: "https://github.com/unified-field-dev/valence",
//!         fields: [
//!             id: { r#type: FieldType::String, primary_key: true, required: true },
//!         ],
//!     }
//! }
//!
//! async fn load_session_user(
//!     id: &str,
//!     v: &valence::Valence,
//! ) -> valence::Result<Option<User>> {
//!     let row = User::get(
//!         id,
//!         v,
//!         valence::use_!(r#"When your browser presents a **session cookie**, we **load the matching user account** so sign-in can continue. The application uses this only to establish who is signed in for that request."#),
//!     )
//!     .await?;
//!     println!("session user loaded: {}", row.is_some());
//!     Ok(row)
//! }
//! ```
//!
//! Observable outcome: `get` returns the entity option for the declared purpose, and the
//! purpose string is captured for the catalog. Omitting `repository:` fails schema /
//! trait parse or codegen. Every Model / Query entry point requires `use_!(...)`.
//!
//! ## Variant: trait, Unscoped, and connection loads
//!
//! ```rust,ignore
//! use valence::{use_, QueryCore};
//!
//! NamedQueryAll::query(&v, valence::use_!(r#"On the **admin picker**, we **list named entities** so an operator can choose which record to open. Only people with access to that admin surface use this list."#)).await?;
//! QueryCore::execute(builder, valence::use_!(r#"When Valence runs a **graph walk** across registered models, we **execute that query** so deletion and connection tools can traverse related rows. Platform operators and automation use the result."#)).await?;
//!
//! // HasOne edge load — purpose on the navigator that starts the fetch
//! let profile = user.get_profile(
//!     &v,
//!     valence::use_!(r#"On your **account page**, we **follow the profile link** from your user record so we can **show your display name**. Only you see this page for your account."#),
//! ).await?;
//!
//! // ManyToMany relate
//! permission.relate_to_owner_record(
//!     &principal_id,
//!     &v,
//!     valence::use_!(r#"When an admin **grants ownership**, we **write the owner edge** so Gauge can enforce who may approve later requests. Operators see the updated owners on the permission detail."#),
//! ).await?;
//! ```
//!
//! Next: [install the data-use catalog at boot](#install-the-data-use-catalog-at-boot),
//! then open Data uses cards / `/valence/unscoped-uses` in valence-uf-app.
//!
//! # Install the data-use catalog at boot
//!
//! Install the catalog once at host boot, before the router serves its first request, so
//! valence-uf-app lists every use the deployment declares. The host's `build.rs` runs
//! `uf-valence-data-use-scan`, which reads the server, every crate it links, and each
//! out-of-process component the host lists under `[target.'cfg(any())'.dependencies]`.
//! Cargo resolves those entries without compiling them, so a Chronon binary or Photon
//! service shows up in the catalog without being linked into the server.
//!
//! ## Prerequisites
//!
//! - A host `build.rs` that calls `valence_data_use_scan::generate` with
//!   `HostPackage::FromBuildScript`. The scan crate's Getting started has the full script and
//!   the inventory manifest.
//! - The generated `data_uses.rs` included once in the server crate. It defines
//!   `data_use_catalog()`.
//!
//! ## Install at startup
//!
//! ```rust
//! use valence::data_use::{DataOp, DataUse, DataUseCatalog, DataUseTarget};
//!
//! // A real host includes the generated function instead:
//! // include!(concat!(env!("OUT_DIR"), "/data_uses.rs"));
//! fn data_use_catalog() -> DataUseCatalog {
//!     DataUseCatalog::from_entries(vec![DataUse {
//!         purpose: "When a counter **ticks on schedule**, we **update its value** so the dashboard shows the latest count.".into(),
//!         file: "counter-app-worker/src/tick.rs".into(),
//!         line: 18,
//!         crate_name: "counter-app-worker".into(),
//!         repository: "https://github.com/unified-field-dev/counter-app".into(),
//!         target: DataUseTarget::Schema("counter".into()),
//!         op: DataOp::Update,
//!         method: "update".into(),
//!         connection: None,
//!         referenced_schema: None,
//!         via_trait: None,
//!     }])
//! }
//!
//! fn main() {
//!     DataUseCatalog::install(data_use_catalog()).expect("one install per process");
//!     let installed = DataUseCatalog::global();
//!     assert!(installed.is_some());
//!     println!("data-use rows: {}", installed.map_or(0, DataUseCatalog::len));
//! }
//! ```
//!
//! Observable outcome: [`DataUseCatalog::global`] returns the installed catalog, and Data uses
//! pages list the worker's `update` row next to the server's own uses. When `global()` is
//! `None`, valence-uf-app shows a wiring error instead of an empty list. A second
//! [`DataUseCatalog::install`] returns [`CatalogInstallError::AlreadyInstalled`] and keeps the
//! first catalog, which points at two boot paths in the host.
//!
//! # Defer-to-edge read privacy
//!
//! Satellite rows such as audit history often should be readable exactly when the parent
//! record is readable. Declare that on the satellite **read** policy with `defer_to_edge`
//! naming a HasOne / Record edge (usually `source`).
//!
//! After `always_block` / `always_allow` / `block` / `allow` buckets run, Valence loads the
//! parent through that edge (fetch as System, evaluate Read as the viewer) and recurses.
//! Missing or null edges, missing parents, cycles, and depth over [`DEFER_TO_EDGE_MAX_DEPTH`]
//! deny with [`Error::Privacy`]. A misnamed edge that is not on the schema returns
//! [`Error::Validation`].
//!
//! ## Prerequisites
//!
//! - Parent and satellite schemas registered (codegen / `valence_schema!` inventory).
//! - The named edge exists as a connection or Record field on the satellite.
//!
//! ## Declare and check
//!
//! ```rust,ignore
//! use valence::prelude::*;
//! use valence::privacy_policies::common::SYSTEM_ONLY;
//!
//! valence_schema! {
//!     InvoiceHistory {
//!         repository: "https://github.com/unified-field-dev/valence",
//!         table: "invoice_history",
//!         version: "0.1.0",
//!         policies: {
//!             read: {
//!                 always_allow: [SYSTEM_ONLY],
//!                 defer_to_edge: "source",
//!             },
//!             create: { allow: [SYSTEM_ONLY] },
//!             update: { always_block: [valence::privacy_policies::common::BLOCK_ALL] },
//!             delete: { allow: [SYSTEM_ONLY] },
//!         },
//!         fields: [
//!             id: { r#type: FieldType::String, primary_key: true, required: true },
//!             source: { r#type: FieldType::Record("invoice"), required: true },
//!         ],
//!         connections: [
//!             source: {
//!                 table: "invoice",
//!                 cardinality: HasOne,
//!                 required: true,
//!                 on_delete: Cascade,
//!             },
//!         ],
//!     }
//! }
//!
//! // Viewer who can read the invoice can read history; others get Error::Privacy.
//! PrivacyEvaluator::check_entity_read(history_schema, &history_json, &valence).await?;
//! ```
//!
//! Observable outcome: `Ok(())` when parent Read allows the viewer; `Err(Error::Privacy(_))`
//! when the parent denies, the edge is missing, or a cycle/depth guard trips. List/query
//! paths that call `check_entity_read` per row inherit the same rule, so union queries
//! cannot bypass parent ACL once the satellite adopts `defer_to_edge`.
//!
//!
//! ## Denials, cycles, and depth
//!
//! Primary deny paths use the same entry point as allow:
//!
//! ```rust,ignore
//! // Parent Read denies the viewer
//! let err = PrivacyEvaluator::check_entity_read(history_schema, &history_json, &stranger)
//!     .await
//!     .unwrap_err();
//! assert!(matches!(err, Error::Privacy(_)));
//! ```
//!
//! Missing or null edges, missing parents, cycles, and depth over
//! [`DEFER_TO_EDGE_MAX_DEPTH`] (8) also return [`Error::Privacy`]. A misnamed
//! edge that is not on the schema returns [`Error::Validation`].
//!
//! ```bash
//! cargo run -p privacy-defer-to-edge
//! cargo test -p uf-valence-core --test defer_to_edge
//! ```
//!
//! Next: adopt this policy on Record History product tables.
//!
//! # Currency fields
//!
//! Ledger and product schemas store money as one value: an ISO [`CurrencyCode`] and a signed
//! `amount_minor` integer. That keeps FX and float rounding out of the persistence path, and
//! codegen exposes `where_{field}_code` / `where_{field}_minor` for filters. Use this when a
//! row carries a monetary amount (journal lines, prices, budgets).
//!
//! ## Prerequisites
//!
//! - Schema registered with `FieldType::Currency` (macro or codegen host).
//! - [`Valence`] built with a backend that supports typed JSON cells (mem, SQLite, Postgres, Surreal, …).
//!
//! ## Declare, write, and filter
//!
//! ```rust,ignore
//! use valence::prelude::*;
//! use valence::{use_, Currency, CurrencyCode, FieldType, IntPredicate};
//!
//! valence_schema! {
//!     Line {
//!         repository: "https://github.com/unified-field-dev/valence",
//!         table: "line",
//!         version: "0.1.0",
//!         database: /* DatabaseFromEngine */,
//!         fields: [
//!             id: { r#type: FieldType::String, primary_key: true, required: true },
//!             amount: { r#type: FieldType::Currency, required: true },
//!         ],
//!     }
//! }
//!
//! let row = Line::new(Currency::new(CurrencyCode::Usd, -1_250))?;
//! Line::create(row, &valence, valence::use_!(r#"For the **currency filter demo**, we **seed a line item with an amount** so later queries can find matching USD rows by code and minor units. Developers reading the crate docs use this example."#)).await?;
//! let hits = Line::query(&valence, valence::use_!(r#"In the **currency filter demo**, we **find USD lines with negative minor amounts** so readers can see typed amount predicates against seeded rows. Developers reading the crate docs use this result."#))
//!     .where_amount_code(CurrencyCode::Usd)
//!     .where_amount_minor(IntPredicate::LessThan(0))
//!     .await?;
//! assert!(!hits.is_empty());
//! ```
//!
//! Observable outcome: matching rows include the seeded id and amount. Unknown ISO codes fail at
//! deserialize / construct time ([`CurrencyError`] / [`ParseCurrencyCodeError`]). Cross-currency
//! [`Currency::checked_add`] returns an error. Empty filter results mean no row matched (not a
//! typed error). Next: [DateTime unix storage](#datetime-unix-storage) for timestamps on the same
//! models, or catalog scenario `query-filter-currency` in `valence-e2e`.
//!
//! # DateTime unix storage
//!
//! `FieldType::DateTime` keeps the Model API on `chrono::DateTime<Utc>` while SQL and Surreal
//! cells store signed UTC **unix milliseconds** (integers below 1e11 are read as legacy seconds, so
//! such rows mis-order in predicates until rewritten). Predicates take chrono values and emit numeric
//! comparisons on the wire. Prefer this for event times and audit stamps so adapters share one
//! integer layout.
//!
//! ## Prerequisites
//!
//! - Schema field typed as `FieldType::DateTime`.
//! - Serde on generated models uses [`datetime_unix`] (codegen applies this automatically).
//!
//! ## Declare, write, and filter
//!
//! ```rust,ignore
//! use chrono::{TimeZone, Utc};
//! use valence::prelude::*;
//! use valence::{use_, DateTimePredicate, FieldType};
//!
//! valence_schema! {
//!     Event {
//!         repository: "https://github.com/unified-field-dev/valence",
//!         table: "event",
//!         version: "0.1.0",
//!         database: /* DatabaseFromEngine */,
//!         fields: [
//!             id: { r#type: FieldType::String, primary_key: true, required: true },
//!             at: { r#type: FieldType::DateTime, required: true },
//!         ],
//!     }
//! }
//!
//! let at = Utc.timestamp_millis_opt(1_700_000_000_123).single().unwrap();
//! Event::create(Event::new(at)?, &valence, valence::use_!(r#"For the **DateTime filter demo**, we **seed an event at a known unix timestamp** so later equality filters have a concrete row to match. Developers reading the crate docs use this example."#)).await?;
//! let hits = Event::query(&valence, valence::use_!(r#"In the **DateTime filter demo**, we **find events at the seeded unix timestamp** so readers can see chrono predicates map to stored milliseconds. Developers reading the crate docs use this result."#))
//!     .where_at(DateTimePredicate::Equals(at))
//!     .await?;
//! assert_eq!(hits[0].at().timestamp_millis(), 1_700_000_000_123);
//! ```
//!
//! Observable outcome: `Equals` / `After` / `Before` return the expected rows; a far-future
//! `After` returns empty. Reads still accept legacy RFC3339 strings for migration. Next:
//! [Currency fields](#currency-fields) when amounts share the schema, or
//! `query-filter-datetime` in the e2e catalog.
//!
//! # Topologies
//!
//! Valence is an **in-process** ORM: one host process owns [`Valence`] / [`DatabaseRouter`].
//! There is no coordinator/worker daemon split.
//!
//! ## Embedded (one process)
//!
//! Engine runs in-process (`mem`, `sqlite`, `indradb`, Surreal embedded). No external database
//! required for the canonical path.
//!
//! ## Remote (wire)
//!
//! The host process is a client to an external database (Postgres, MongoDB, Redis, Surreal
//! remote). Start the service, set the URL env var, then run one example process.
//!
//! Runnable catalog: [`examples/README.md`](https://github.com/unified-field-dev/valence/blob/main/examples/README.md)
//! (walkthrough ladder) and crate [`README.md`](https://github.com/unified-field-dev/valence/blob/main/valence/README.md#how-to-run-examples).
//!
//! # Getting started
//!
//! Follow these steps in order. Each linked API page includes details for that task.
//!
//! ## 1. Choose and wire storage
//!
//! | Backend | Type | Feature | Topology | When to use |
//! |---------|------|---------|----------|-------------|
//! | In-memory | [`InMemoryBackend`] | `mem` (default) | [embedded](#embedded-one-process) | Local experiments; tests |
//! | SQLite | [`SqliteBackend`] | `sqlite` | [embedded](#embedded-one-process) | Durable single-host store |
//! | IndraDB | [`IndradbBackend`] | `indradb` | [embedded](#embedded-one-process) | Graph-oriented workloads |
//! | SurrealDB | [`SurrealEmbeddedBackend`] | `surreal` | [embedded](#embedded-one-process) | Surreal engine in-process |
//! | Postgres | [`PostgresBackend`] | `postgres` | [remote](#remote-wire) | Wire Postgres (`DATABASE_URL`) |
//! | MongoDB | [`MongoBackend`] | `mongodb` | [remote](#remote-wire) | Wire Mongo (`VALENCE_MONGODB_URI`) |
//! | Redis | [`RedisBackend`] | `redis` | [remote](#remote-wire) | Wire Redis (`VALENCE_REDIS_URL`) |
//!
//! ### Select a backend in the schema
//!
//! A schema does not contain a backend instance. Its `database:` field points to a stable
//! [`DatabaseFromEngine`] evaluator. The evaluator combines:
//!
//! - a **logical name** (for example `"default"`) that must match
//!   [`ValenceBuilder::add_backend`], and
//! - an **engine ID** exported by the selected adapter.
//!
//! Define `COUNTER_DB` for the backend you enable:
//!
//! | Backend | `COUNTER_DB` declaration |
//! |---------|--------------------------|
//! | In-memory | `Database::from_engine("default", MEM_ENGINE_ID)` |
//! | SQLite | `Database::from_engine("default", SQLITE_ENGINE_ID)` |
//! | IndraDB | `Database::from_engine("default", INDRADB_ENGINE_ID)` |
//! | SurrealDB | `Database::from_engine("default", SURREAL_ENGINE_ID)` |
//! | Postgres | `Database::from_engine("default", POSTGRES_ENGINE_ID)` |
//! | MongoDB | `Database::from_engine("default", MONGODB_ENGINE_ID)` |
//! | Redis | `Database::from_engine("default", REDIS_ENGINE_ID)` |
//!
//! Then use that evaluator in the same Counter schema:
//!
//! ```ignore
//! use valence::{Database, DatabaseFromEngine, FieldType, valence_schema};
//!
//! // Choose the engine constant for the enabled backend.
//! pub const COUNTER_DB: DatabaseFromEngine =
//!     Database::from_engine("default", valence::MEM_ENGINE_ID);
//!
//! valence_schema! {
//!     Counter {
//!         repository: "https://github.com/unified-field-dev/valence",
//!         table: "counter",
//!         version: "0.1.0",
//!         description: "Simple counter",
//!         database: COUNTER_DB,
//!         fields: [
//!             id: { r#type: FieldType::String, primary_key: true, required: true },
//!             value: { r#type: FieldType::Integer, required: true },
//!         ],
//!     }
//! }
//! ```
//!
//! Omitting `database:` selects [`DEFAULT_IN_MEMORY`] (`"default"` +
//! [`MEM_ENGINE_ID`]). If that router key is absent, the current runtime falls back to its
//! active/default backend. Declare `database:` explicitly for clear behavior and for any runtime
//! with multiple backends.
//!
//! **In-memory first run:**
//!
//! ```rust
//! # #[cfg(feature = "mem")]
//! use std::sync::Arc;
//! # #[cfg(feature = "mem")]
//! use valence::{
//!     Database, DatabaseFromEngine, FieldType, InMemoryBackend, Valence, MEM_ENGINE_ID,
//!     valence_schema,
//! };
//!
//! # #[cfg(feature = "mem")]
//! const COUNTER_DB: DatabaseFromEngine =
//!     Database::from_engine("default", MEM_ENGINE_ID);
//!
//! # #[cfg(feature = "mem")]
//! valence_schema! {
//!     Counter {
//!         repository: "https://github.com/unified-field-dev/valence",
//!         table: "counter",
//!         version: "0.1.0",
//!         database: COUNTER_DB,
//!         fields: [
//!             id: { r#type: FieldType::String, primary_key: true, required: true },
//!             value: { r#type: FieldType::Integer, required: true },
//!         ],
//!     }
//! }
//!
//! # #[cfg(feature = "mem")]
//! # #[tokio::main]
//! # async fn main() -> valence::Result<()> {
//! # #[cfg(feature = "mem")]
//! let valence = Valence::builder()
//!     .add_backend("default", Arc::new(InMemoryBackend::new()))
//!     .build()?;
//! # #[cfg(feature = "mem")]
//! assert_eq!(valence.backend_for_table("counter")?.engine_id(), MEM_ENGINE_ID);
//! # #[cfg(feature = "mem")]
//! # Ok(())
//! # }
//! ```
//!
//! Runnable: `cargo run -p uf-valence --example quickstart --features mem`
//!
//! ## 2. Declare schemas
//!
//! Schemas are the typed contracts Valence registers and (via codegen) turns into models.
//!
//! ```ignore
//! use valence::{
//!     Database, DatabaseFromEngine, FieldType, MEM_ENGINE_ID, valence_schema,
//! };
//!
//! const COUNTER_DB: DatabaseFromEngine =
//!     Database::from_engine("default", MEM_ENGINE_ID);
//!
//! valence_schema! {
//!     Counter {
//!         repository: "https://github.com/unified-field-dev/valence",
//!         table: "counter",
//!         version: "0.1.0",
//!         description: "Simple counter",
//!         database: COUNTER_DB,
//!         fields: [
//!             id: { r#type: FieldType::String, primary_key: true, required: true },
//!             value: { r#type: FieldType::Integer, required: true },
//!         ],
//!     }
//! }
//! ```
//!
//! Replace `MEM_ENGINE_ID` with the engine constant from the table in step 1 when the Counter
//! belongs on another backend.
//!
//! See [`valence_schema!`] and [`valence_trait_schema!`] for the DSL field reference.
//! Minimal schema example: workspace [`examples/minimal-schema`](https://github.com/unified-field-dev/valence/blob/main/examples/minimal-schema/).
//! Macros and `valence-codegen` share one syn DSL parser (`valence-schema-dsl`), so
//! host `schemas/*_valence_schema.rs` files accept the same syntax and semantics
//! (including `database:` evaluators).
//!
//! ### Declare and ensure TTL
//!
//! Add `ttl: { seconds: N }` on a table schema (create-only clock). After backends are
//! registered, call [`Valence::ensure_ttl_for_all`] once — it scrapes the schema registry
//! for every TTL table (no hand list). See the [`ttl`] module for capabilities, the reserved
//! [`ttl::EXPIRE_AT_FIELD`], and the Deferred (info) and Unsupported (warn) boot notices. Hosts wire
//! `valence_platform::ttl_sweep::register_ttl_service` so Deferred engines delete expired rows.
//!
//! ## 3. Set up build-time codegen
//!
//! Typed [`Model`] impls are **generated at compile time** from schema files under
//! `schemas/` (for example `widget_valence_schema.rs`). Add a build dependency and a
//! one-line `build.rs`:
//!
//! ```toml
//! [dependencies]
//! uf-valence = { git = "https://github.com/unified-field-dev/valence", package = "uf-valence", features = ["mem"] }
//!
//! [build-dependencies]
//! uf-valence-codegen = { git = "https://github.com/unified-field-dev/valence", package = "uf-valence-codegen" }
//! ```
//!
//! ```ignore
//! // build.rs
//! fn main() {
//!     valence_codegen::build().expect("valence codegen failed");
//! }
//! ```
//!
//! Include generated models (this is what must be linked for typed CRUD and inventory):
//!
//! ```ignore
//! valence::include_generated_models!();
//! ```
//!
//! Schema files under `schemas/` are **scan inputs** for codegen; they are not
//! `mod`-linked. End-to-end proof: workspace [`examples/codegen-host`](https://github.com/unified-field-dev/valence/blob/main/examples/codegen-host/) and
//! [`examples/product-model-host`](https://github.com/unified-field-dev/valence/blob/main/examples/product-model-host/). See the
//! [valence-codegen](../valence_codegen/index.html) crate docs for custom roots via
//! `build_with` / `CodegenConfig`.
//!
//! ## 4. Use generated models (CRUD)
//!
//! After codegen, call [`Model`] methods with a [`Valence`] runtime:
//!
//! ```ignore
//! use valence::{use_, Model};
//!
//! // Widget is generated from schemas/widget_valence_schema.rs
//! let created = Widget::create(widget, &valence, valence::use_!(r#"In the **CRUD demo**, we **create a demo widget row** so later reload and update steps have a generated model instance to work with. Developers reading the crate docs use this example."#)).await?;
//! let loaded = Widget::get(created.id(), &valence, valence::use_!(r#"After create in the **CRUD demo**, we **reload the widget by id** so readers can confirm the generated get path returned the same row. Developers reading the crate docs use this result."#)).await?;
//! Widget::update(created.id(), updated, &valence, valence::use_!(r#"In the **CRUD demo**, we **replace the widget with updated fields** so readers can see a full-row update on a generated model. Developers reading the crate docs use this result."#)).await?;
//! Widget::delete(created.id(), &valence, valence::use_!(r#"At the end of the **CRUD demo**, we **queue widget deletion** so readers can see how generated delete starts the durable removal path. Developers reading the crate docs use this result."#)).await?;
//! ```
//!
//! ### Choose a deletion mode
//!
//! Valence offers two deletion modes that share one DAG prepare + authorize path. Pick
//! **queued** when the graph is large or must survive process restarts; pick **now** when the
//! work fits the current request and you want the rows gone before the handler returns.
//! Product hosts (for example Neutrino vault delete) use **now**, then tear down Gauge ACL
//! bundles only after physical rows succeed.
//!
//! - **Queued** — [`Model::delete`] / [`queue_delete_entity`] authorize the DAG, mark
//!   `pending_deletion`, and dispatch a durable run. Use this for large or retry-heavy graphs.
//!   The run row is written and read as the requesting actor through
//!   [`DeletionService`], so the host platform's
//!   `valence_deletion_run` policies decide who can follow it (typically the requester and
//!   platform admins).
//! - **Now** — [`Model::delete_now`] / [`delete_entity_now`] authorize and physically apply the
//!   DAG in the current future. Use this for bounded request work (for example a secret with a
//!   handful of versions). Cross-backend deletes are sequential and not transactional; retry is
//!   safe because missing nodes succeed.
//!
//! ```rust,ignore
//! use valence::{use_, Model};
//!
//! // Bounded current-request hard delete.
//! Project::delete_now("small-project", &session_valence, valence::use_!(r#"When a **bounded project graph** fits the current request, we **erase that project immediately** so related rows are gone before the handler returns. The signed-in operator who requested removal uses this outcome."#)).await?;
//!
//! // Durable background path for large DAGs.
//! Project::delete("large-project", &session_valence, valence::use_!(r#"When a **large project graph** must survive restarts, we **queue project deletion** so a background worker can finish the durable removal run. Operators who requested teardown rely on that queued outcome."#)).await?;
//! ```
//!
//! Next: [Delete now](#delete-now) for the synchronous path alone, or continue to multi-backend
//! routing below.
//!
//! ### Delete now
//!
//! Synchronous deletion authorizes every CascadeDelete node under the requesting actor, then
//! applies the DAG in the current future (cache invalidation, ownership completion, and Delete
//! side effects included). Call it from request handlers and product teardown when the fan-out
//! is bounded; do not use it as a substitute for Chronon-backed queued delete on large graphs.
//!
//! **Prerequisites:** session [`Valence`] with Delete privacy for every cascade target; root not
//! already `pending_deletion`.
//!
//! ```rust,ignore
//! use valence::{use_, delete_entity_now, Model};
//!
//! Project::delete_now("small-project", &session_valence, valence::use_!(r#"For a **bounded project deletion graph**, we **remove the project and its cascade targets in-request** so teardown completes before the handler returns. The operator who started teardown uses this outcome."#)).await?;
//! // Dynamic table path:
//! delete_entity_now("project", "small-project", &session_valence).await?;
//! assert!(Project::get("small-project", &session_valence, valence::use_!(r#"After immediate deletion, we **load the project by id again** so we can confirm the row is gone before continuing teardown. The same request path uses this check only."#)).await?.is_none());
//! ```
//!
//! Missing roots succeed (idempotent). [`Error::PendingDeletion`] means a queued run already owns
//! the root — wait for that worker instead of racing `delete_now`. Partial cross-backend failure
//! may leave earlier nodes applied; retry the same call safely. Next: [Choose a deletion
//! mode](#choose-a-deletion-mode) if you are still deciding queued vs now.
//!
//! Product-shaped schemas and connections: [`examples/product-model-host`](https://github.com/unified-field-dev/valence/blob/main/examples/product-model-host/).
//!
//! ## 5. Route multiple backends
//!
//! One [`Valence`] holds a heterogeneous [`DatabaseRouter`]. Schema `database:` evaluators
//! pick the router key per table.
//!
//! ```rust,no_run
//! # #[cfg(feature = "mem")]
//! # async fn demo() -> valence::Result<()> {
//! use std::sync::Arc;
//! use valence::{InMemoryBackend, Valence, router_key, MEM_ENGINE_ID};
//!
//! let primary = router_key("primary", MEM_ENGINE_ID);
//! let valence = Valence::builder()
//!     .add_backend("primary", Arc::new(InMemoryBackend::new()))
//!     .add_backend("archive", Arc::new(InMemoryBackend::new()))
//!     .default_backend_key(primary)
//!     .build()?;
//! # let _ = valence;
//! # Ok(())
//! # }
//! ```
//!
//! Runnable: `cargo run -p uf-valence --example multi_backend --features mem`
//!
//! Heterogeneous engines (mem Project ↔ sqlite Task) with hop + query:
//! `cargo run -p cross-backend-model-host`. Walkthrough: [`examples/README.md`](https://github.com/unified-field-dev/valence/blob/main/examples/README.md).
//!
//! ## 6. Inject host ports
//!
//! Optional builder methods wire secrets, actor identity, endpoints, and telemetry:
//! [`ValenceBuilder::secret_provider`], [`ValenceBuilder::actor_factory`],
//! [`ValenceBuilder::endpoint_resolver`], [`ValenceBuilder::telemetry_sink`].
//!
//! Port table and reference impls: [`valence_core::ports`]. Storage adapter contract and
//! third-party checklist: [`DatabaseBackend`]. Router semantics: [`DatabaseRouter`].
//!
//! ```rust
//! # #[cfg(feature = "mem")]
//! # fn demo() -> valence::Result<()> {
//! use std::sync::Arc;
//! use valence::{
//!     ConsoleSink, EnvSecretProvider, InMemoryBackend, JsonActorFactory, NoopEndpointResolver,
//!     Valence,
//! };
//!
//! let _valence = Valence::builder()
//!     .add_backend("default", Arc::new(InMemoryBackend::new()))
//!     .secret_provider(Arc::new(EnvSecretProvider))
//!     .actor_factory(Arc::new(JsonActorFactory))
//!     .endpoint_resolver(Arc::new(NoopEndpointResolver))
//!     .telemetry_sink(Arc::new(ConsoleSink))
//!     .build()?;
//! # Ok(())
//! # }
//! ```
//!
//! ## How the pieces link together
//!
//! ```text
//! schemas/*.rs ──► build.rs (valence_codegen::build) ──► $OUT_DIR/generated_models.rs
//!   (scan inputs)                                              │
//!                                                              │ include_generated_models!
//!                                                              ▼
//!                                              impl Model + inventory submit
//!                                                              │
//!                              SchemaRegistry ◄────────────────┤
//!                                                              ▼
//!                                              typed CRUD on Valence
//!                                                              │
//!                              Valence runtime ◄── DatabaseRouter / backends
//! ```
//!
//! **Dependency rules:** `valence-core` owns ports and runtime (no engine SDK);
//! `valence-backend-*` advertise open `ENGINE_ID`s; the public crate re-exports behind features;
//! apps own schema roots and call `valence-codegen` from `build.rs`; one operation stays on
//! one backend; host adapters inject at boot.
//!
//! # Next steps
//!
//! | Task | Start here |
//! |------|------------|
//! | **Example walkthrough** | [`examples/README.md`](https://github.com/unified-field-dev/valence/blob/main/examples/README.md) |
//! | Schema DSL fields | [`valence_schema!`], [`valence_trait_schema!`] |
//! | Build-time codegen | [valence-codegen](../valence_codegen/index.html), [`examples/codegen-host`](https://github.com/unified-field-dev/valence/blob/main/examples/codegen-host/) |
//! | Wire storage | [`Valence::builder()`], [`InMemoryBackend`] |
//! | Model CRUD | [`Model`], [`examples/product-model-host`](https://github.com/unified-field-dev/valence/blob/main/examples/product-model-host/) |
//! | Multi-backend routing | [`DatabaseRouter`], `multi_backend` example |
//! | Cross-backend hop + query | [`examples/cross-backend-model-host`](https://github.com/unified-field-dev/valence/blob/main/examples/cross-backend-model-host/) |
//! | Hybrid multi-logical | `hybrid_multi_logical` example (`hybrid,mem`) |
//! | Custom adapter | [`DatabaseBackend`], [`examples/acme-valence-backend-stub`](https://github.com/unified-field-dev/valence/blob/main/examples/acme-valence-backend-stub/) |
//! | Surreal inventory bootstrap | [`examples/embedded-bootstrap`](https://github.com/unified-field-dev/valence/blob/main/examples/embedded-bootstrap/) |
//! | SQLite | [`SqliteBackend`], `quickstart_sqlite` example |
//! | IndraDB | [`IndradbBackend`], `quickstart_indradb` example |
//! | Surreal embedded | [`SurrealEmbeddedBackend`], `surreal_embedded` example |
//! | Postgres | [`PostgresBackend`], `quickstart_postgres` (env-gated) |
//! | MongoDB | [`MongoBackend`], `quickstart_mongodb` (env-gated) |
//! | Redis | [`RedisBackend`], `quickstart_redis` (env-gated) |
//! | Admin runtime | [`SchemaRegistry`], [`QueryCore`], [`examples/admin-runtime-host`](https://github.com/unified-field-dev/valence/blob/main/examples/admin-runtime-host/) |
//! | Config / env vars | crate [`README.md`](README.md) |
//! | How to run examples | [`examples/README.md`](https://github.com/unified-field-dev/valence/blob/main/examples/README.md) |
//!
//! # Entry points
//!
//! - [`prelude`] — ergonomic schema authoring imports
//! - [`Valence`] / [`ValenceBuilder`] — runtime assembly
//! - [`valence_schema!`] — schema DSL macro
//! - [`Model`] — generated CRUD surface
//! - [`DatabaseBackend`] / [`DatabaseRouter`] — storage ports
//!
//! # Prerequisites and gotchas
//!
//! - Enable backend features explicitly (`mem` is on by default).
//! - Product schemas and codegen roots belong in **your** application.
//! - Wire adapters (postgres/mongodb/redis) need live URLs; examples skip cleanly when unset.
//! - SurrealDB support lives in `valence-backend-surreal` (feature `surreal`), not in core ports.
//! - Generated models (or macro-expanded schemas) must be linked into the binary or
//!   `inventory` will not see them.
//!
//! # Runnable examples
//!
//! **Walkthrough ladder:** [`examples/README.md`](https://github.com/unified-field-dev/valence/blob/main/examples/README.md)
//! — quickstarts, workspace hosts, and testkit hop fixtures in order.
//!
//! Canonical path (see crate README **How to run examples**):
//!
//! ```bash
//! cargo run -p uf-valence --example quickstart --features mem
//! cargo run -p uf-valence --example quickstart_sqlite --features sqlite
//! cargo run -p uf-valence --example multi_backend --features mem
//! cargo test -p codegen-host
//! cargo run -p cross-backend-model-host
//! ```
//!
//! | Example | Features | Notes |
//! |---------|----------|-------|
//! | `quickstart` | `mem` | Schema + mem boot + registry proof |
//! | `quickstart_sqlite` | `sqlite` | Embedded SQLite |
//! | `multi_backend` | `mem` | Multiple logical backends |
//! | `hybrid_multi_logical` | `hybrid,mem` | Hybrid primary, several logical names |
//! | `surreal_embedded` | `surreal` | Surreal mem engine |
//! | `quickstart_indradb` | `indradb` | Embedded IndraDB |
//! | `quickstart_postgres` | `postgres` | Requires `DATABASE_URL` |
//! | `quickstart_mongodb` | `mongodb` | Requires `VALENCE_MONGODB_URI` |
//! | `quickstart_redis` | `redis` | Requires `VALENCE_REDIS_URL` |
//! | `quickstart_telemetry` | `mem,telemetry-console` | Console telemetry sink |
//!
//! Workspace hosts (see [`examples/README.md`](https://github.com/unified-field-dev/valence/blob/main/examples/README.md)):
//! `minimal-schema`, `codegen-host`, `product-model-host`, `cross-backend-model-host`,
//! `admin-runtime-host`, `embedded-bootstrap`, `acme-valence-backend-stub`, `privacy-actor-ports`, `privacy-defer-to-edge`.
//! Hop crates (`hop-pair-model-host`, `hop-chain-model-host`) are testkit/matrix fixtures only.

extern crate self as valence;

mod include_generated;

/// Table-level TTL policy, stamp helpers, and ensure entry points.
pub use valence_core::ttl;
pub use valence_core::*;
pub use valence_macros::*;

#[cfg(feature = "telemetry-console")]
pub use valence_telemetry::*;

#[cfg(feature = "mem")]
pub use valence_backend_mem::{
    install_default_mem_router, InMemoryBackend, ENGINE_ID as MEM_ENGINE_ID,
};

#[cfg(feature = "sqlite")]
pub use valence_backend_sqlite::{
    SqliteBackend, ENGINE_ID as SQLITE_ENGINE_ID, PRIMARY as SQLITE_PRIMARY,
};

#[cfg(feature = "postgres")]
pub use valence_backend_postgres::{
    PostgresBackend, ENGINE_ID as POSTGRES_ENGINE_ID, PRIMARY as POSTGRES_PRIMARY,
};

#[cfg(feature = "mongodb")]
pub use valence_backend_mongodb::{
    MongoBackend, ENGINE_ID as MONGODB_ENGINE_ID, PRIMARY as MONGODB_PRIMARY,
};

#[cfg(feature = "indradb")]
pub use valence_backend_indradb::{
    IndradbBackend, ENGINE_ID as INDRADB_ENGINE_ID, PRIMARY as INDRADB_PRIMARY,
};

#[cfg(feature = "hybrid")]
pub use valence_backend_hybrid::{
    CachePolicy, CacheRules, HybridBackend, HybridBackendBuilder, ENGINE_ID as HYBRID_ENGINE_ID,
    PRIMARY as HYBRID_PRIMARY,
};

#[cfg(feature = "redis")]
pub use valence_backend_redis::{
    RedisBackend, ENGINE_ID as REDIS_ENGINE_ID, PRIMARY as REDIS_PRIMARY,
};

#[cfg(feature = "surreal")]
pub use valence_backend_surreal::{
    bootstrap_embedded_router, connect_embedded_at_path, extract_id_from_record_display,
    extract_id_from_select_value, register_embedded_logical_names,
    register_embedded_logical_names_slices, shared_router_with_embedded_logical_names,
    surreal_record_id_for, EmbeddedEngine, RegisterEmbeddedLogicalNamesOptions, SDb,
    SurrealEmbeddedBackend, SurrealMemBackend, ENGINE_ID as SURREAL_ENGINE_ID,
};

#[cfg(all(feature = "surreal", feature = "surreal-inventory"))]
pub use valence_backend_surreal::{
    bootstrap_embedded_router_from_inventory, collect_distinct_embedded_surreal_logical_names,
    register_embedded_logical_names_from_inventory, DEFAULT_EMBEDDED_SURREAL_LOGICAL_NAMES,
};

#[cfg(all(feature = "surreal", feature = "surreal-connect-env"))]
pub use valence_backend_surreal::{
    connect_embedded_from_env, database_from_env, embedded_engine_from_env, embedded_path_from_env,
    namespace_from_env,
};

#[cfg(all(feature = "surreal", feature = "surreal-remote"))]
pub use valence_backend_surreal::SurrealRemoteBackend;

/// Hidden re-exports for generated model code and platform migrations.
#[doc(hidden)]
pub mod __internal {
    pub use valence_core::__internal::{CompiledQuery, QueryCompiler};
}

/// Ergonomic imports for schema authoring and generated models.
pub mod prelude {
    pub use crate::{
        valence_schema, valence_trait_schema, Cardinality, Currency, CurrencyCode, Database,
        DatabaseEvaluator, DatabaseFromEngine, FieldChange, FieldOperation, FieldType, IdHolder,
        JsonAsSerdeError, Model, Mutation, MutationKind, OnDelete, RecordId, Reference, Role,
        SideEffect, Validator, WithReference, DEFAULT_IN_MEMORY, DEFAULT_IN_MEMORY_ROUTER_KEY,
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn public_crate_reexports_core() {
        let _ = router_key("default", KnownEngines::INMEMORY_MEM);
    }

    #[cfg(feature = "mem")]
    #[tokio::test]
    async fn mem_feature_wires_backend() {
        let valence = Valence::builder()
            .add_backend("default", Arc::new(InMemoryBackend::new()))
            .build()
            .expect("build");
        assert_eq!(valence.active_backend().unwrap().engine_id(), MEM_ENGINE_ID);
    }

    #[cfg(feature = "surreal")]
    #[tokio::test]
    async fn surreal_feature_wires_backend() {
        use surrealdb::engine::local::Mem;

        let db = valence_backend_surreal::SDb::init();
        db.connect::<Mem>(()).await.expect("connect");
        db.use_ns("test").use_db("test").await.expect("ns");
        let valence = Valence::builder()
            .add_backend("default", Arc::new(SurrealEmbeddedBackend::new(db)))
            .build()
            .expect("build");
        assert_eq!(
            valence.active_backend().unwrap().engine_id(),
            SURREAL_ENGINE_ID
        );
    }
}
