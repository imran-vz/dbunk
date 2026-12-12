# dbunk — Domain Context

dbunk is a native desktop database client (Rust + GPUI) for exploring data,
running queries and managing connections across PostgreSQL, MySQL, SQLite,
ClickHouse, Redis, Microsoft SQL Server and Cassandra. This file is the canonical domain glossary. New work
should reuse these terms rather than coining synonyms.

The Tauri/React app was retired (ADR-0001). Entries below that name React
components, `src/` files or Tauri commands describe that retired host and are
kept until the native equivalents are documented.

## Top-level entities

- **Connection** is a saved database endpoint with an engine, environment,
  safety policy and organization metadata. The native form edits a redacted
  `DevelopmentEngineConnection`. Credentials are separate inputs.
- **Stored Connection** is the backend's `StoredConnection` enum. The profile
  records the engine tag, endpoint and settings in SQLite. SQL Server and
  Cassandra use separate variants with a shared network record. Credentials
  come from the selected credential store when the connection opens.
  PostgreSQL keeps its legacy `ssl` mirror, with `tlsOptions` taking precedence.
  PostgreSQL Allow tries plaintext first. Only an initial access rejection
  can trigger one encrypted retry on the selected address. SQLx operations
  refuse this mode.
  Kerberos uses a macOS ticket over verified TLS or mandatory GSS
  encryption. A GSS session also encrypts cancellation requests. PostgreSQL
  password files are matched per endpoint. SQLx reads a fresh credential
  for each acquisition and keeps that connection out of the shared cache.
  SQL Server strict mode requires verified TLS before PRELOGIN. Always
  Encrypted uses SQL or Entra authentication on a separate JDBC session
  with a pinned local keystore or versioned Azure Key Vault key. Its
  bound values are ephemeral and participate in the review digest.
  MySQL reads `mysqlTls` or maps the legacy switch to preferred or disabled.
  ClickHouse supports HTTP and native TCP, both with optional verified TLS.
  Redis, SQL Server and Cassandra have explicit TLS and verification switches.
  SQLite supports private in-memory sessions and local files with optional SQLCipher encryption. Each
  attachment can inherit the main key, use a separate key or remain
  plaintext. Legacy cipher formats can use an encrypted read-only snapshot.
  Trusted SQLite extension metadata pins the library digest. Certificate fields
  contain file paths. See [native coverage](docs/adapter-coverage.html).
- **Managed Server** — a local database server that dbunk itself
  provisioned and whose lifecycle dbunk owns (create, start, stop,
  destroy-with-data). Backed by a container runtime (Docker in v1),
  with the data directory on a **named volume owned by the Managed
  Server**, so the container and the data have independent lifetimes.
  A separate entity from **Connection**, following the Bastion Server
  precedent: provisioning creates one Managed Server plus one
  Connection that points at it (the Connection wears a managed-server
  badge in the UI). Deleting that Connection merely forgets the
  endpoint; **Destroy** is the distinct, deliberately destructive
  action on the Managed Server that removes both container and volume.
- **Managed Server Status** — `Running` / `Starting` / `Stopped` /
  `Orphaned`. Always derived live from the container runtime at
  observation time, never trusted from the stored record (mirroring
  Connection `status` being runtime-only). `Starting` covers dbunk's
  auto-start-on-connect wait, surfaced to the user as a boot delay.
  `Stopped` means the container exists but is not running, regardless
  of who stopped it (dbunk or an external `docker stop`); it offers
  Start. `Orphaned` means the container is gone (external removal);
  it offers **Recreate** when the named volume survives (data intact)
  and **Remove record** when the volume is gone too. Managed Servers
  are never auto-started at boot (restart policy `no`) and are left
  running when dbunk quits — container state changes only on user
  action or connect intent.
- **Bastion Server** — a reusable saved SSH endpoint used to reach
  database endpoints that are not directly reachable from the user's
  machine. It owns one active SSH credential, separate from any
  database credential on a Connection.
- **Driver Options** are non-secret per-connection settings in the
  `driver_options` column. PostgreSQL uses `PgDriverOptions`, including
  alternate hosts, target session attributes, host ordering, channel binding,
  timeouts, application name, time zone,
  search path and default role.
  Other engines use the validated subset of `AdapterOptions`. The backend
  rejects unsupported combinations before connecting. A PostgreSQL
  `defaultRole` is the target of SET ROLE, distinct from the app's role label.
- **SSH Tunnel** forwards one database endpoint through a Bastion Server.
  SQL Server needs a fixed port over SSH. Redis Cluster and Sentinel require
  direct access to discovered nodes. Cassandra uses one contact point for SSH
  and accepts explicit peer mappings for direct connections. SQLite has no network endpoint.
- **Active Connection** — the one currently selected in the sidebar; drives
  the schema explorer (relational engines) or keyspace browser (Redis), the
  overview / server tab, and any newly opened tab.
- **Environment** — a Connection's operator-assigned deployment identity:
  `development`, `test`, `staging`, or `production`. It defaults to
  `development` and supplies the inherited Safe Mode level. Environment is
  policy input, not a claim about server identity.
- **Production Identity** — the consistent UI treatment derived from a
  Connection whose Environment is `production`. It makes the selected target
  visible across workspaces and confirmation flows; it is not itself an
  enforcement boundary.
- **Safe Mode** — a Connection policy level: `disabled`, `protected`, or
  `strict`, plus `inherit`. Inherited levels resolve development and test to
  disabled, staging to protected, and production to strict. `protected`
  requires a confirmed override for destructive or unknown writes and for row
  mutations (staged table edits and legacy row writes); `strict` requires one
  for every write.
- **Safety Policy** — the backend-resolved combination of Environment, Safe
  Mode, and relational read-only. It is asserted before every write-capable
  command dispatch. UI warnings explain policy but cannot enforce it.
- **Statement Class** — a SQL statement's backend classification as `read`,
  `dml`, `ddl`, `transaction`, `session`, or `unknown`, with boundedness and
  destructiveness where relevant. Classification fails closed and never
  enters refusal or audit records with the original SQL text.
- **Confirmed Override** — a deliberate `confirmed: true` unlock of an
  operation that `protected` or `strict` Safe Mode would otherwise refuse. It
  is recorded in a bounded, class-labels-only local audit. Confirmation never
  overrides relational read-only.
- **Engine** identifies PostgreSQL, MySQL, SQLite, ClickHouse, Redis,
  SQL Server or Cassandra.
- **Storage Class** determines the backend dispatch path. PostgreSQL, MySQL,
  SQLite and ClickHouse use the relational dispatcher. Redis uses the
  key-value dispatcher. SQL Server and Cassandra use native sessions for
  TDS and CQL. The class is derived from the engine and never persisted.
- **Remote session** is a SQL Server or Cassandra session shared by the
  connection's open tabs. Queries run serially. A reviewed write is bound to
  the source text and session generation. Any intervening user query
  invalidates that review. An interrupted stream retires the session.
  Stopping a request cannot guarantee that the server rolled a write back.
  A reviewed grid change targets one base table. It checks key metadata
  and guards updates and deletes against the original data. SQL Server
  confirms multi-row edits only after commit. Cassandra confirms each row
  independently, so the confirmed prefix survives a later conflict.
- **Debugger session** is a PL/pgSQL listener owned by a dedicated query
  tab's backend process. It targets a routine and one other backend PID
  belonging to the same login and database. Reconnecting drops the handle.
- **Pinned result** is one in-memory copy of a completed selection or
  retained grid. Compare matches exact, non-null keys. A destination can
  stage the pin as an editable insert, subject to its own write policy.
  The pin does not retain a connection handle. Treat the values as sensitive.
- **Pinned structure** holds bounded snapshots of up to 64 tables' catalog
  metadata. The comparison reports unavailable categories. A migration
  preview can suggest adding nullable columns in the same dialect and
  widening selected PostgreSQL or SQL Server types. It also covers eligible indexes and constraints. It cannot execute DDL.
- **File import review** captures driver-validated batches and SQL on encrypted
  temporary storage. Applying consumes the review once. Completed batches
  survive cancellation or failure of a later batch.
- **Whole-table export** reads the relation again. It ignores the grid's
  selection, ordering and page. File comparison sorts two completed exports
  by key on disk. Script conversion uses grid column metadata and takes
  every value from the selected file.

## Schema model (relational class only)

The following entities apply only to engines whose `storage_class()` is
`Relational`. Keyvalue engines (Redis) have no schemas, no tables, no row
identity; see the **Keyspace model** section below.

- **Schema** — a namespace inside a database (PostgreSQL, MySQL); SQLite
  uses main, temp and attached databases. ClickHouse calls them databases. The UI
  treats them uniformly as schemas.
- **Schema Explorer** — the schemas + tables + views tree shown in the
  sidebar. PostgreSQL derives its explorer-compatible relation lists from the
  Object Catalog; other relational engines retain their native explorer
  loaders.
- **Object Ref** — the stable PostgreSQL identity of one catalog object:
  `kind + schema + name + identityArgs`. `identityArgs` disambiguates routine
  overloads, while empty and null schema spellings canonicalize to the same
  key.
- **Object Catalog** — the typed, capped PostgreSQL inventory loaded once per
  connection generation. It covers schema-scoped relations, routines,
  sequences, types, domains, and extensions plus database-scoped list-only
  event triggers, roles, and tablespaces. A disconnect invalidates the
  generation so a late response cannot resurrect cached metadata.
- **Object Viewer** — the `object` Workspace Tab for one Object Ref. It shows
  reconstructed definition SQL and kind-specific facts, restores without
  auto-connecting, and loads its description after the connection becomes
  active. Functions and procedures expose **Edit source**, which opens the
  Routine Editor. List-only catalog entries have no Object Viewer.
- **Schema Baseline** — one table's complete captured structure in the
  engine-neutral schema-edit model (Plan 033, ADR-0016), with server facts,
  a Drift Token and its editability (`Editable` or `ReadOnly` with reasons).
- **Schema Draft** — the editable copy of a Schema Baseline. Every column,
  key, index and constraint carries an origin (`Existing` or `New`); keys and
  indexes reference columns by origin, so a rename is never drop plus add.
- **Schema Change Set** — the object- and field-level result of
  `diff(baseline, draft)`, in review order, with destructive flags.
- **Schema Edit Preview** — a planner's rendering of a draft: statements,
  atomic or standalone groups and engine notes. Apply re-renders it and
  refuses unless it equals the reviewed one.
- **Drift Token** — opaque, engine-specific evidence that a table is unchanged
  since capture (PostgreSQL OID and xmins, SQLite `schema_version`, a hash of
  the MySQL introspection). A mismatch at apply is `BaselineChanged`.
- **Table Designer** — the retired Tauri `table-designer` tab for creating
  one PostgreSQL table. The native app has no table designer; legacy import
  does not carry its drafts. Creating and dropping tables in the Schema
  Editor is Plan 033 phase 4.
- **Schema Editor** — the Structure tab's draft mode on PostgreSQL, MySQL and
  SQLite (Plan 033, ADR-0016). It edits a Schema Draft with live diff tints,
  then reviews the Schema Change Set, its impact and the exact SQL of the
  Schema Edit Preview before a gated apply.
- **Routine Editor** — the shared create/edit dialog for PostgreSQL functions
  and procedures. It round-trips Routine Source fields into one typed
  `createFunction` or `createProcedure` operation; edit mode always uses
  `orReplace`, while C/internal routines remain read-only.
- **Schema Relationships** — the foreign-key graph used to render the schema
  map. Loaded lazily per-schema.
- **Schema Map** — the visual graph of relational tables and their
  foreign-key relationships.
- **Table-Level Schema Map** — a Schema Map scoped to one table workspace
  subtab, showing the current Table Card, directly referenced Table Cards,
  directly referencing Table Cards, and the Relationship Edges connecting
  those direct neighbors.
- **Table Card** — one table's visual node in the Schema Map.
- **Junction Table Card** — a Table Card identified as representing a
  many-to-many association through its real foreign-key relationships; the
  Schema Map still shows the real Relationship Edges rather than replacing
  them with a synthetic direct edge.
- **Column Row** — one column entry inside a Table Card.
- **Trigger Indicator** — a Schema Map signal on a Table Card or Column Row
  that database trigger metadata exists for that table or explicitly targets
  that column.
- **Relationship Edge** — one visual line for one foreign-key constraint
  between Table Cards.
- **Relationship Cardinality** — the backend-provided classification for a
  Relationship Edge, derived from database constraints where possible and
  accompanied by a reason when the classification needs explanation.
- **Relationship Detail Popover** — the popup shown when a Relationship Edge
  is selected.
- **Focused Table** — the selected Table Card whose directly referencing and
  directly referenced Table Cards, plus connected Relationship Edges, remain
  emphasized while unrelated graph elements dim.
- **Focused Relationship Edge** — the selected Relationship Edge whose two
  endpoint Table Cards remain emphasized while unrelated graph elements dim.
- **Table Structure** — columns, primary key, foreign keys, indexes, and
  constraints for one table. On PostgreSQL it also carries the table's user
  triggers (with their four-way enabled state), row-level-security policies,
  explicit privileges, and row-security flags (ADR-0011). Includes a
  **capabilities** flag that tells the frontend which fields are populated for
  the active engine. Relational-only; Redis uses **Key Metadata** instead.
- **Routine Source** — the `arguments`, `returns`, `body`, `language`, and
  header attributes (`volatility`, `strict`, `securityDefiner`, `parallel`)
  reported for a function or procedure. They are text the backend accepts
  back verbatim in `createFunction` / `createProcedure { orReplace: true }`,
  so editing a routine never parses `pg_get_functiondef` output.
- **Row Identity** — the columns used to address a single row. On the
  legacy `load_table_data` path the frontend still picks them via
  `pickRowIdentity` (primary key, else a non-null unique index; keyless
  tables render **read-only**). Table Browse is backend-authoritative:
  primary key, else the smallest qualifying unique index (valid,
  immediate, non-partial, non-expression, all-non-nullable; ties by
  index name), else a virtual identity (`ctid` on ordinary heaps,
  `(tableoid, ctid)` on partitioned tables), else `none`.
  `stable_order_columns` / `pickRowIdentity` are
  unchanged for non-browse engines and the dark-period live path.
- **Result Mutation** — the PostgreSQL-only analyze, preview, and atomic apply
  workflow for editing rows represented by a table browse or query result.
  It is distinct from ClickHouse **Pending Mutation**, which is an already
  submitted asynchronous database operation.
- **Mutation Draft** — the frontend-owned, identity-keyed collection of
  **Staged Changes** for one table browse or one query result. A draft survives
  pagination, refresh, and result-budget release until an explicit lifecycle
  boundary discards it or a reviewed apply succeeds.
- **Staged Change** — one uncommitted row update, delete, or insert inside a
  Mutation Draft. A staged change stores its original guard values, proposed
  values, inclusion state, and stable change ID; it never means DML has run.
- **Virtual Key** — an ordered, persisted set of projected columns selected by
  the user as a row-identity claim when PostgreSQL cannot prove or project a
  primary/unique identity. It is guarded as a full projected row and is never
  treated as a database uniqueness constraint.
- **Result Mutation Scope** — the stable owner key for a Mutation Draft: one
  table tab, or one query tab + execution + result-set index. A **Result
  Mutation Handle** pairs that scope with its **Generation** so stale analysis,
  preview, and apply completions cannot mutate a recreated draft.

## Keyspace model (keyvalue class only)

The following entities apply only to engines whose `storage_class()` is
`KeyValue` (Redis today). See ADR-0002 for the storage-class fork and
ADR-0005 for the writes-by-default posture.

- **Database (Redis)** — a numbered keyspace, 0–15 on standalone. Selected
  per connection record (`dbNumber` field); the per-session DB switcher is
  a Tier-2 deferral. Conceptually parallel to a relational **Schema**, but
  flat (no nested tables).
- **Key** — a single record in the keyspace. Has a name (bytes; usually
  UTF-8), a **type** (`string` | `hash` | `list` | `set` | `sorted set` |
  `stream` | `JSON`), a **TTL** (live-decrementing seconds remaining; `-1`
  for never expires), an **encoding** (Redis's internal representation —
  `embstr`/`raw`/`listpack`/`ziplist`/`quicklist`/`intset`/`hashtable`/
  `skiplist`/`ReJSON-RL`/…), and an opaque **value** whose shape depends on
  the type. Bitmap, HyperLogLog, and Geo keys render as their underlying
  type (`string`, `string`, `sorted set`) with a secondary type-aware panel.
- **Key Metadata** — the analogue of **Table Structure** for the keyvalue
  class. Carries type, TTL, encoding, `OBJECT REFCOUNT` / `IDLETIME` /
  `FREQ`, size summary (element count for collections, byte length for
  strings), and a watch/refresh toggle. Returned by the `fetch_key_metadata`
  Tauri command; rendered in the **Key Inspector**'s right-hand metadata
  drawer.
- **Keyspace Browser** — the sidebar for keyvalue connections (parallel to
  the relational **Schema Explorer**). Hybrid shape: a lazy prefix tree
  (splits keys on a configurable separator, default `:`), a search input
  that swaps the panel into flat-result mode, and a type-filter chip row.
  Driven by `SCAN MATCH` with cursor pagination; the full keyspace is never
  materialised in memory.
- **Pub/Sub Session** — a dedicated `redis-rs` connection backing one open
  `pubsub` tab. Holds active `PSUBSCRIBE` patterns and a 10k-message ring
  buffer (configurable to 50k). Lives for the lifetime of the tab; survives
  app restart in paused state. Distinct from the multiplexed connection
  used for every other operation.
- **Command History Entry** — a record of one CLI-tab command (command
  text, status, runtime, executed_at, db number). Cap 1000 entries per
  connection. Persisted in the `redis_command_history` SQLite table —
  separate from `query_history` because the shapes differ (no SQL/DDL
  split, no row count).

## Workspace model

- **Shell regions** — **Activity rail**, **Navigator**, **Object tab
  strip**, **Results pane** (with its **status strip**), **Dock**,
  **Status bar**, **Sash**, and **Panel** are the redesigned shell's
  regions, defined canonically in [`designs/DESIGN-SYSTEM.md` §3](https://github.com/imran-vz/dbunk/blob/40f5b86ad687c078e0832e5228411601216f81b8/designs/DESIGN-SYSTEM.md). Use
  those names verbatim; the definitions live there, not here.
- **Workspace Shell** — the contents of the main area when a connection is
  active. Forks on the active connection's storage class (ADR-0002): the
  **Relational Workspace** renders the object navigator +
  `table`/`query`/`object`/`table-designer` tab kinds; the **KeyValue Workspace** renders the keyspace browser +
  `key`/`cli`/`pubsub`/`server` tab kinds. The app shell (top bar,
  connections list, settings, credential onboarding) is shared.
- **Workspace Tab** — an open tab in the main area. Relational kinds:
  `table` (the data browser), `query` (the SQL editor), and `object` (the
  PostgreSQL Object Viewer), plus `table-designer` (a persisted new-table
  draft). Keyvalue kinds:
  `key` (multi-instance, one per inspected key), `cli` (singleton REPL),
  `pubsub` (singleton subscription monitor), `server` (singleton INFO /
  health view; also the default-opened tab when a Redis connection becomes
  active). The active tab is identified by its **active tab ID**.
- **Table Session** — the per-table client-side session for a relational
  `table` Workspace Tab. Identified by `(connectionId, schema, table)`, not
  by table name alone. Owns the loaded **Table Data**, loaded **Table
  Structure**, pending **Cell Edit** buffer, write lifecycle status, and the
  caller-facing **Edit Outcome** actions for cell-edit commit, row insert, and
  row delete. Export, copy-table, schema-map, DDL, and maintenance workflows
  are table-adjacent but remain outside the Table Session.
- **Table Browse** — the PostgreSQL-only server-backed path that pages,
  filters, and sorts a relation on a dedicated read-only tokio-postgres
  socket. Filters bind every value as `($N::text)::<cast_type>` using
  `format_type`; keyset paging covers identity order (including `ctid` on
  ordinary heaps and `(tableoid, ctid)` on partitioned tables, PostgreSQL
  14+) and everything else falls back to labeled offset.
  Estimated counts use `reltuples` or `EXPLAIN`; exact `COUNT(*)` is a
  separate command. It is separate from the SQLx pool and from the live
  `load_table_data` path, which remains canonical for every engine until
  the grid is switched over. Other engines stay on `load_table_data`.
- **Browse Request** — one Table Browse command keyed by
  `(connectionId, tabId, requestId)`. `requestId` is a frontend-monotonic
  u64 per tab. A newer request for the same tab supersedes the older one
  (queued requests drop, in-flight requests are protocol-cancelled). Queue
  wait on the single per-Connection socket is bounded at 10 seconds.
- **Browse Filter** — a tagged predicate: `comparison` (eq/neq/lt/lte/gt/gte +
  value), `textMatch` (contains/notContains/startsWith/endsWith + value),
  `isNull` / `isNotNull`, `inList` (required non-empty values), or a raw SQL
  WHERE fragment. Typed filters AND-combine; a raw fragment is wrapped as
  `(<fragment>)` and AND-combined with any typed filters. Raw mode runs with
  the Connection's privileges inside the read-only browse transaction;
  cancellation is the recourse for an expensive fragment.
- **Grid Preferences** — a versioned JSON document of per-table browse UI
  state (page size, sort, typed filters, raw filter text, filter/sort
  history capped at 20 entries, named presets, optional column widths).
  Persisted in `table_grid_prefs` keyed by `(connectionId, schema, table)`.
  The backend treats the document as opaque validated JSON.
- **Table Seeding** — generating and inserting fake rows into an
  *existing* relational table (relational class only; `not_applicable`
  for keyvalue engines). Backend-owned: the frontend submits a **Seed
  Spec** and the Rust side introspects the table structure, generates
  constraint-respecting values, and inserts in batches inside one
  transaction — all-or-nothing, so a failed seed never leaves partial
  rows. NOT NULL, type, foreign-key (values sampled from the parent
  table's real rows), and unique invariants are guaranteed by
  construction; CHECK constraints and triggers are attempted, and a
  database rejection rolls back the run and surfaces the engine's own
  error verbatim. A foreign key whose parent table is empty fails fast
  before generation ("seed the parent first") — seeding never cascades
  writes to other tables. Table-adjacent like export and copy-table:
  it lives outside the Table Session. Distinct from the lightweight
  frontend mock-INSERT-SQL generator (`src/lib/mock-data.ts`), which
  remains a copy-to-clipboard preview tool, not the engine. The native
  app seeds PostgreSQL, MySQL (InnoDB) and SQLite tables. ClickHouse, having no
  transactions, gets all-or-nothing from a single atomic INSERT block and
  caps a run accordingly (ADR-0014).
- **Seed Spec** — the user-authored input to one Table Seeding run:
  row count, an optional random seed (auto-picked and displayed when
  omitted, so every run is reproducible), and per-column settings —
  generator choice (defaulted from column type plus name-based
  semantic inference, e.g. `email` → emails), a NULL rate for
  nullable columns, value ranges/lists/constants, or skip-column
  (emit the database `DEFAULT`; automatic for identity columns).
  Text-like columns also carry a **Length Range** and, where it applies,
  locales and a realism setting (fictional-safe by default).
- **Seed Preview** — the first rows an edited Seed Spec would produce for
  the inspected table, built without touching the database. With the
  recipe's own seed it shows what the run inserts, except that foreign-key
  values show as sampled from the parent and unique sequences start at
  zero; without one it uses an illustrative seed and says so. It reports
  the errors Prepare would, and is display only: Apply always runs the
  exact reviewed recipe.
- **Length Range** — the inclusive minimum and maximum character length a
  generated value may have: the user's choice limited by the column's
  capacity and by what the generator can produce. Values are built to a
  length inside it, never truncated to fit.
- **Query History Entry** — a record of one executed query (sql, connection,
  status, runtime, optional error). Capped at 200 entries, persisted in
  SQLite.
- **Saved Query** — a named, persisted SQL snippet with optional connection
  pinning and a favorite flag. Stored in SQLite. The schema reserves an
  `ownerId` field so a future cloud-sync layer can plug in
  without migration (ADR-0003).
- **Cell Edit** — a pending change to one cell, keyed by row index inside
  the loaded page. Buffered in memory and committed in a transaction.
  Relational-only.
- **Result Mutation** — the PostgreSQL-only backend contract for changing
  rows represented by a Table Browse page or SQL result. It analyzes column
  origins, validates a Mutation Plan, produces a DML Preview, and applies the
  plan all-or-nothing on a dedicated read-write socket. It remains dark until
  Plan 006 activates one frontend flow; legacy mutation commands are distinct.
- **Mutation Analysis** — a non-executing extended-protocol Parse/Describe of
  one statement, or direct inspection of one named relation. It resolves
  `table_oid` and column attnums, classifies writability from `attgenerated`,
  `attidentity`, defaults, and system-column origins, and caches the result
  behind an `analysisId`. A missing snapshot returns `analysisExpired`.
- **Mutation Plan** — an ordered set of typed PostgreSQL update, delete, and
  insert operations referencing one Mutation Analysis snapshot. User values
  are text parameters with catalog-derived casts; apply revalidates the plan
  and commits it all-or-nothing with `lock_timeout` and per-operation conflict
  attribution.
- **Mutation Draft** — the future client-side, identity-keyed collection of
  staged row changes and captured original values. Plan 006 owns this frontend
  model. A draft builds a Mutation Plan but is not itself database work and is
  unrelated to ClickHouse Pending Mutation state.
- **Virtual Key** — a versioned, persisted, ordered user-selected column set
  used when a relation has no projected proven identity. It is a user claim,
  not a database constraint, so operations use full-row guards and reject a
  result affecting more than one row.
- **DML Preview** — the display-only statements and ordered text parameters
  produced from a Mutation Plan. Apply uses the same builder and analysis
  snapshot. Preview content, SQL, parameters, and row values are never logged.
- **DDL Plan** — an ordered list of typed PostgreSQL Object Operations. The
  backend validates and renders those operations; neither preview nor apply
  accepts arbitrary generated statement text from the frontend. Routine
  bodies are the one opaque field: they are sealed in a renderer-chosen
  dollar quote rather than validated as SQL (ADR-0011). The renderer, not the
  statement classifier, decides that revokes, disabled triggers, disabled
  row security, and dropped policies are destructive.
- **DDL Preview** — the exact, display-only statements generated from a DDL
  Plan, including summaries, destructive flags, and atomic or standalone
  groups. It is distinct from DML Preview, which carries bound row-value
  parameters.
- **Drop Impact** — the bounded transitive PostgreSQL dependency set for an
  Object Ref, grouped by dependency depth. It is inspected before a drop;
  CASCADE remains an explicit opt-in and server truncation is disclosed.
- **DDL Statement** — a schema-level change (CREATE/ALTER/DROP). The UI never
  sends DDL text (ADR-0011). PostgreSQL object lifecycle statements are
  generated from typed `PgObjectOp`s and reviewed before apply. Table
  structure edits on PostgreSQL, MySQL and SQLite go through the Schema
  Editor: a per-engine planner renders the Schema Edit Preview, which apply
  re-renders and compares before running it under `WriteIntent::Ddl`
  (ADR-0016). Atomic groups run in a transaction; standalone statements (and
  every MySQL statement, since MySQL DDL commits implicitly) run outside one,
  so earlier statements can remain applied after a later failure.
  Materialized-view refresh is not DDL and deliberately remains on the
  existing safety-confirmed command path. Redis has no schema-shaped
  surface.
- **Pending Mutation** — a single ClickHouse `ALTER TABLE … UPDATE` or
  `ALTER TABLE … DELETE` statement that has been accepted by the server
  and is applying asynchronously across MergeTree parts. Identified by
  `mutation_id` from `system.mutations`, scoped to a specific
  `(connection, database, table)`. The `pending-mutations` module
  (`src/lib/pending-mutations.ts`) drives a batch to a `MutationOutcome`
  (`completed` / `failed` / `timeout`); consumers — `commitTableEdits`,
  `deleteSelectedTableRows`, future async DDL — translate that outcome
  into their own status surface and decide what to refresh.
  Distinct from a **Cell Edit**: a Cell Edit is the user's intent
  (buffered in memory); a Pending Mutation is the server-side work
  produced when that intent commits on an async engine.
- **Edit Outcome** — the caller-facing terminal result of one
  store-action-driven write (cell-edit commit, row insert, row delete).
  A tagged union on `kind`: `"completed" | "failed" | "timeout" |
  "noop"`, returned by the action that initiated the write so the
  caller can react to its own operation's result without subscribing
  to shared status state. Synchronous engines (PG/MySQL/SQLite)
  resolve to `completed` or `failed`; `timeout` is reachable only on
  async engines — ClickHouse, where the action drives a **Pending
  Mutation** batch to terminal state before resolving. The `noop`
  variant is returned when the action found nothing to commit (no
  edits, no rows after filtering); the UI does not render a banner
  for it. Distinct from the lifecycle status the store keeps in
  `tableEditsCommitStatus` (`running` / `queued` intermediate states
  for the UI badge); the Edit Outcome is the truth a caller awaits,
  the lifecycle status is a best-effort view for badge rendering and
  concurrent-op gating.
- **DDL Outcome** — the caller-facing terminal result of applying a DDL Plan:
  success with applied-statement count and runtime, cancellation, or a typed
  PostgreSQL object error. A database or lock failure records the failing
  statement and how many earlier standalone statements applied, so callers
  refresh stale catalog and description caches after a partial apply. The
  structure editor keeps its `completed | failed | noop` outcome shape for
  both engines; for PostgreSQL the `failed` reason is the typed object error
  formatted against the reviewed preview's statement summaries, and a partial
  apply still runs the structure/data refresh fan-out while keeping the
  pending batch for edit-and-retry. Materialized-view refresh has a runtime
  result but is not a DDL Outcome.
- **Query Outcome** — the caller-facing terminal result of one
  `runQuery` invocation — i.e. the outcome of executing one SQL
  statement on a `query`-kind **Workspace Tab**. A tagged union on
  `kind`: `"completed" | "failed" | "noop"`, returned by the store
  action so the panel can await its own operation's result. `completed`
  carries `runtimeMs` and `rowCount`; the row data itself is written
  to the store's `queryPreviews` slot and persists across tab unmount
  (the **Query History Entry** also writes there, regardless of the
  outcome that flows back to the caller). `noop` covers the five
  short-circuit paths: no tab, wrong tab kind, already running,
  empty query after trim, no Tauri backend. The UI does not render
  a banner for `noop`. Distinct from the lifecycle status the store
  keeps in `queryStatus` (`running` only), which exists to keep the
  Run button disabled and the panel labelled "Running…" across tab
  unmounts.

## Live state

- **Health Check** — a `SELECT 1` ping that verifies a connection is alive.
  Fired every 30 seconds by a foreground tick (ADR-0007).
- **Connection Diagnosis** — what the **Test Connection** button runs
  (`diagnose_connection`, ADR-0006): the connect ladder stepwise —
  tunnel → DNS → TCP → TLS → authentication → database — each stage
  passed with detail, failed with a typed kind and message, or skipped
  with a reason, plus the server's own encryption state from
  `pg_stat_ssl` and warnings (`notEncrypted`,
  `poolHostnameVerificationCaOnly`, `productionWithoutVerification`).
  Available in edit mode: a blank password makes the backend hydrate
  the saved credential, so the secret never crosses IPC.
- **Last Activity** — ISO-8601 timestamp on the connection record. Bumped
  whenever a query or connect succeeds (ADR-0003).
- **Database Overview** — the storage-class-shaped landing payload for an
  active connection. Per ADR-0002 it is a **tagged union**:
  - **Relational Overview Stats** (`kind: "relational"`) — aggregate counts
    (tables, schemas, rows, indexes, connections) plus byte sizes (database
    / table / index). Fetched in a single round trip per connection. Row
    counts use planner estimates from `pg_class.reltuples` (PG) or exact
    counts from `system.parts.rows` (CH), not exact counts on PG.
  - **KeyValue Overview Stats** (`kind: "keyvalue"`) — Redis-shaped: server
    identity (version, mode, uptime), per-DB keyspace counts, memory
    (used/peak/rss/fragmentation/maxmemory/policy), clients
    (connected/max/blocked), replication (role + replica count or master
    link), modules (name + version), optional slow log, optional persistence
    summary. Per-section degradation when source commands are restricted
    (e.g. managed Redis blocking `INFO replication`).

## Persistence layout

Everything lives in the profile directory (by default
`~/Library/Application Support/dbunk Native`): the `dbunk.sqlite` database
(schema and credential-storage modes, including the single-blob keychain
entry used only in keychain mode, are ADR-0003) plus a lazily
created `pubsub-captures/` directory of raw JSONL streams from pub/sub
tabs with **Record to file** on (never auto-pruned; users manage them
manually). For the current table list, read the migrations in
`backend/src/storage.rs` rather than a snapshot here. The native app opens an
explicit profile directory instead (`just run-native` uses
`~/Library/Application Support/dbunk Native`).

## Process model

- **Backend facade** — `Backend` in `backend/src/backend.rs` (crate
  `dbunk_lib`, `isolated-profile` feature) is the only surface the native
  host calls. It is an opaque, cloneable handle over an explicitly opened
  profile (`open_fixture`, `open_native_profile`); raw `AppState` and storage
  stay crate-private, and `compile_fail` doctests enforce that. Its async
  methods run on the host's multi-thread Tokio runtime, take admission,
  and delegate to **Services** and **Engine Dispatch**. It replaces the
  retired **Tauri command** layer (`#[tauri::command]` functions in
  `src-tauri/src/lib.rs`, invoked from React via `tauriInvoke`).
- **Host** — the desktop shell that runs the backend: the native GPUI app in
  `apps/native`. It supplies a Tokio runtime handle, an **Event Sink** per
  stream and lifecycle inputs (window label, focus, document replacement,
  teardown) and calls the **Backend facade**. Nothing in `backend/` names a
  UI framework (ADR-0001; `backend/src/host.rs`).
- **Event Sink** — how the backend delivers one stream's typed events to the
  **Host** (the `EventSink` trait in `backend/src/host.rs`; any
  `Fn(T) -> Result<(), SinkClosed>` closure is one). Synchronous and
  non-blocking; a refused event means the stream is lost. Serialization, if
  a host needs any, happens inside the sink.
- **Service** — host-neutral functions over `&AppState` that own connection
  resolution, the safety policy and the audit for one family, so a **Host**
  cannot skip them. Examples: `query_session::service` and `connections`.
  The **Backend facade** calls them; other families still keep this logic in
  the facade module itself (`backend/src/backend/`).
- **Engine Dispatch** — the `dispatch` module
  (`backend/src/dispatch.rs`) routes engine-aware operations to
  the right per-engine implementation. Public functions open with one
  match on `engine.storage_class()`, then delegate to either
  `dispatch::relational::*` (PG/MySQL/SQLite/CH; module
  `dispatch/relational.rs`) or `dispatch::keyvalue::*` (Redis; module
  `dispatch/keyvalue.rs`) — see ADR-0002. Within each class, dispatch
  matches exhaustively over the `DatabaseEngine` variants of that class —
  no wildcards — so adding an engine forces every operation to make an
  explicit choice. Cross-class operations return one of two error shapes
  at the routing layer: `not_implemented_yet` (in scope for this engine
  but not built yet — see ADR-0002) or `not_applicable` (the operation
  does not exist on this engine's class; e.g. `fetch_table_structure`
  returns this for Redis). Relational-only operations live entirely
  under `dispatch::relational::*`; keyvalue-only operations (`scan_keys`,
  `fetch_key_metadata`, `run_redis_command`, `redis_pubsub_*`,
  `fetch_keyvalue_overview`) live entirely under `dispatch::keyvalue::*`.
- **Engine UI Policy** (historical: retired React frontend; no native
  equivalent is documented yet) — the frontend mirror to Engine Dispatch
  (`src/lib/engine-policy.ts`). A pure `Record<DatabaseEngine,
  EnginePolicy>` where `EnginePolicy` is a discriminated union on
  `storageClass` (ADR-0002): shared base `{ engine, connectionForm }`
  plus either a `RelationalEnginePolicy` arm (structure-view labels —
  "Primary key" vs "Sorting key", "Indexes" vs "Skip indices" — plus
  `rowCountKind` exact/estimate, `hasForeignKeys`, `foreignKeysUnsupportedCopy`,
  `schemaMapNoForeignKeysCopy`) or a `KeyValueEnginePolicy` arm
  (`defaultDbNumber`, `maxDbNumber`, `keyTypeIcons`, `pubSubSupported`,
  `transactionsSupported`, `destructiveCommands` — the last a hand-kept
  mirror of the Rust list in `backend/src/redis/destructive_commands.rs`).
  **Connection-form policy** (`ConnectionFormPolicy`) is itself a
  tagged union on `kind` (ADR-0002): `host-auth` (PG/MySQL — carries
  `defaultPort`, `showSslToggle`), `clickhouse-http` (CH —
  `defaultPortHttp`, `defaultPortHttps`), `redis` (`defaultPort`,
  `defaultDbNumber`, `maxDbNumber`), `file` (SQLite). The `kind`
  discriminator names the **form shape**, not the engine; multiple
  engines (PG + MySQL) can share a `kind`. The unified
  `ConnectionForm` component switches on `policy.kind` to decide
  which engine-specific fields to render, and validates via
  `validateConnection(policy, value, mode)` — one shared function,
  mode-aware password rule.
  Storage-class-specific components narrow via the
  `relationalPolicy(engine)` / `keyvaluePolicy(engine)` helpers; deep
  call sites do not re-narrow. `TypeScript`'s `Record` enforces
  exhaustiveness — a new engine variant won't compile until its policy
  is filled in. Scope is **engine-level only**: per-table mutation
  decisions stay on `TableStructure.capabilities` plus `pickRowIdentity`
  (relational); per-key write gating is computed at the editor render
  site from the connection's auto-read-only state plus the value type
  (keyvalue; see ADR-0005).
- **Credential Backend** — the `CredentialBackend` enum in
  `backend/src/credentials.rs` is the single point of dispatch over
  the three storage modes (`Keychain`, `PlainSqlite`,
  `EncryptedSqlite`). Each variant owns its per-mode I/O in its own
  struct (`KeychainBackend`, `PlainSqliteBackend`,
  `EncryptedSqliteBackend`); the enum's methods are a 3-arm match.
  Public functions (`read_all`, `write_all`, `upsert`, etc.)
  construct a backend via `backend_for(mode, pool)` and delegate.
  Two physical storage areas back the three modes — the OS keychain
  is independent, while Plain and Encrypted SQLite share the
  `credentials` table — and `clear_inactive_storage` is the single
  helper that encodes this topology when the active mode changes.
  Mirrors the **Engine Dispatch** pattern: closed variant set,
  exhaustive dispatch, per-variant logic concentrated, cross-variant
  invariants in one helper.
- **AppState** — the crate-private state every **Service** takes
  (`backend/src/app.rs`): the SQLite pool, the credential context, the
  profile `Paths` and the per-family managers (query sessions, result
  mutations, table browse, PostgreSQL tool jobs, transfers, schema
  comparison). The **Backend facade** owns it; hosts never see it. It
  replaces Tauri's `AppHandle`, which the retired command layer threaded
  through to reach the config directory and keychain.
- **App Shell** (historical) — the retired React root component
  (`src/components/app-shell.tsx`) that owned the top bar, sidebar and the
  foreground health-check loop. Its native counterpart lives in
  `apps/native` and is not documented here yet.
- **Query Session** — a PostgreSQL-only, tab-scoped backend actor owning one
  dedicated protocol connection. It is separate from the SQLx pool and legacy
  `run_query`, and is fenced by renderer owner, window, and connection generation.
- **Table Browse Executor** — a PostgreSQL-only, Connection-scoped backend
  actor owning one dedicated read-only protocol connection for Table Browse.
  At most one executor per Connection and eight across the app, idle-closed
  after 300 seconds, fenced at the same invalidation sites as Query Sessions.
  It reuses the query-session connect spec, TLS, driver options, and
  CancelToken machinery but not the simple-query session actor, because
  bind parameters require the extended query protocol.
- **Query Execution** — one admitted run of SQL text in a Query Session. Its
  shape is chosen before anything is sent and never changes afterwards
  (ADR-0008): a Script is one simple-query request and may hold many
  statements; a Cursor read is one statement declared as a server-side cursor,
  with bound parameters, a row limit, or both; a Bound command is one
  parameterized statement that returns no rows. The cursor and bound shapes
  are reachable only through optional payload fields that no frontend caller
  sends yet. An execution can produce multiple Result Sets and notices, and
  settles after its terminal event is acknowledged through the bounded credit
  protocol. A Script's rows flow from the socket under that credit; a Cursor
  read is fetched and cleaned up first, then delivered. A
  requested Stop that the server answers with 57014 settles as `cancelled`; a
  57014 nobody requested, such as a statement timeout, settles as `failed`.
- **Result Set** — an ordered PostgreSQL protocol result boundary, including
  zero-row column metadata. Retained data is bounded independently from a
  DataRow transiently decoded by the driver.
- **Query Outcome** — terminal status, omission totals, typed truncation
  reasons, structured database error, and protocol-derived transaction state.
  Transaction truth is never inferred from SQL text: it is the status the
  session's own server reports in ReadyForQuery, which holds behind poolers.
- **Connection Pooling** — what sits between dbunk and PostgreSQL, classified on
  connect: direct, session pooler, transaction pooler, or a pooler of unknown
  mode, which is treated as a transaction pooler. Through a transaction pooler
  no session-level SET is sent (it would stay on a shared server process), and
  requests that must reach one server process share one transaction.

## PostgreSQL Tool Job

An in-memory, file-backed PostgreSQL backup or restore owned by the native
`PgToolJobManager`. It exposes typed admission, polling, cancellation, and release;
bounds process output and terminal history; and joins connection teardown before
tunnel/pool invalidation. Backup publishes a complete non-overwriting archive.
Restore is authorized before admission and audited only after success. Plan 019
activates these jobs through global and table-context workspaces; table Restore
reviews the database target. Plan 019 is complete at `ab33968`.
See ADR-0012.

## PostgreSQL Transfer Job

A bounded native CSV import or whole-table CSV export, separate from a
PostgreSQL Tool Job. A short-lived inspection token freezes the relation,
file identity, CSV settings and bounded sample for review. Import maps source
column indices and appends in one transaction; export publishes a complete new
file without replacement. The table Transfer sub-tab owns setup, while the
native manager and app observer retain running jobs after the tab closes.
Lost COMMIT acknowledgement is an unknown outcome requiring target inspection.
Plan 020 is complete at `7745946`; see ADR-0012.


## PostgreSQL Schema Comparison

A **PostgreSQL Schema Comparison** compares the supported ordinary-table
projection between two explicit Connection/schema endpoints on PostgreSQL 16.
It distinguishes directional absence, known changes, equality within scope and
not-comparable fields. Structured references to the selected schemas share a
logical namespace; raw expressions are never rewritten. Types, collations and
other excluded definitions remain outside coverage even when referenced.

Plan 021 currently provides the capture proof and typed native/client foundation,
including bounded value chunks, native catalog capture, deterministic structural
diff results and backend-owned comparison jobs. Jobs reserve both endpoints before
resolution and own cancellation, result retention and reads independently of any
future UI tab. Failure, limit and Rust-process allocation behavior is validated
against owned disposable PG16.15, PG16.14, PG17.11 and TLS fixtures. Plan 022
activates it in the workbench as the Object inspector: a PostgreSQL-only
Schema compare rail destination with explicit endpoints, an application-owned
job observer and a bounded, epoch-fenced result reader. WebView-side process
memory for the activated view was measured on macOS on 2026-10-01. See ADR-0013.
