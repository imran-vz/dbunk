# Roadmap

## Native adapter coverage

The goal is to replace TablePlus and DBeaver for everyday work across seven engines. The [adapter inventory](docs/adapter-coverage.html) lists the current connection, security and workflow gaps for each engine. Verify managed services, failover, certificates and cancellation against disposable servers before treating an adapter as production ready.

All six tabular engines support reviewed edits and whole-table export. The shared grid stages CSV, TSV, JSON, JSON Lines, XML, Parquet and single-sheet Excel imports in encrypted batches. PostgreSQL uses its own review and mapping workflow. Whole tables stream to CSV, TSV, JSON, JSON Lines, XML, XLSX and Parquet, optionally split into a ZIP. Encrypted table pins support key comparisons, reviewed copies, selection of changed or missing rows, guarded updates from comparison results and offline CSV export. Export compares up to 64 tables per side and previews eligible column, index and constraint changes. Redis supports reviewed edits for strings, hashes, lists, sets, sorted-set scores, JSON, streams, time series, filters and sketches.

All six network engines support TLS version bounds. Connection options include PostgreSQL password files, direct TLS and TCP keepalives, macOS Kerberos and GSS encryption, MySQL host and role selection, RSA key pinning, MariaDB Ed25519, Redis address translation and client names, ClickHouse compression, driver deadlines, strict TDS 8, Always Encrypted with typed numeric and temporal parameters and local or Azure Key Vault keys, HGS enclave attestation, Cassandra secure connect bundles and separate SQLCipher attachment keys. SQLite supports verified extensions and can change encryption by copying into a new file. PostgreSQL query tabs can debug PL/pgSQL routines on servers with pldbgapi.

### Hosted providers

Connection import recognizes hosted providers by host name and applies their session endpoint and TLS defaults. A project folder scan adds every database found in `.env` files. See [Hosted providers](docs/CONNECTIONS.md#hosted-providers). Queued:

- Provider tunnels beside SSH: Fly proxy first, then Cloud SQL proxy and AWS SSM. Fly `fly.toml` detection in the folder scan depends on this.
- Bundled provider roots cover PostgreSQL on Supabase and AWS RDS. Queued: the same roots for MySQL and SQL Server on RDS, the GovCloud and China bundles, and a check of a direct Supabase host so its default can be Verify full. DigitalOcean, Aiven and Cloud SQL sign per cluster or project, so their roots cannot ship. Refresh procedure: `backend/src/postgres/tls/roots/README.md`.
- A provider gallery on the new connection page.
- Account connect (provider API keys that list projects and branches) is deferred. It would be the first import path that signs in.
- Turso (libSQL) and Cloudflare D1 need new adapters. CockroachDB and YugabyteDB need a catalog compatibility pass.
- Licensing review of the provider logos in `logos/providers` before release.

### Remaining compatibility work

- Verify enterprise Kerberos, hosted Cassandra discovery, Azure VM identity, Key Vault and HGS on each target deployment. [Local checks](docs/LOCAL_CHECKS.md#disposable-adapter-checks) use simulations for external services.
- PostgreSQL catalog, admin, DDL, copy and edit helpers now use the dedicated driver. A transaction pooler cannot carry session-specific settings between transactions. Debugging requires a session-bound connection and access to the installed pldbgapi extension. MySQL uses UTF-8 on the wire even for legacy expression settings. Some authentication plugins require a different driver.
- Migration suggestions leave destructive, ambiguous and unsupported expressions for manual review. SQLite, InnoDB and SQL Server roll back a reviewed file on conflict. ClickHouse can commit earlier batches. Cassandra uses conditional batches for small single-partition changes and separate statements for other writes.
- SQLite attachments with nonstandard page formats use read-only snapshots. ClickHouse can finalize or hex-encode opaque aggregate columns for browsing and export. Editor queries still need explicit conversion of unsupported states. Redis set replacements and module edits depend on scripting permissions. Strings, hashes, lists and sorted-set scores also support WATCH. See the [connection guide](docs/CONNECTIONS.md) for details.

## Historical PostgreSQL baseline

Some entries below refer to the retired React app. Use the native inventory and the GPUI source to check current availability.

What already works:

| Area | Status | Where |
|---|---|---|
| Sidebar: connections + schemas + tables/views tree | ✅ | `apps/native/src/workspace_shell.rs` (connections; selecting connects), `apps/native/src/navigator_view.rs` (object tree) |
| Workspace overview (stats, recent queries, favorite tables, health banner) | ✅ | `src/components/workspace-overview/*` |
| Query editor + results grid | ✅ | `src/components/query-editor*`, `query-editor/*` |
| Table editor (browse rows, inline cell commit, insert/delete, pending mutations) | ✅ | `src/components/table-editor*`, `src-tauri/src/postgres.rs` |
| Table structure sub-tab (columns, indexes, FKs, constraints, pending DDL) | ✅ | `src/components/table-structure/*`, `fetch_table_structure` |
| Schema relationship map (auto-layout, table nodes, FK edges) | ✅ Phase 2 | `src/components/schema-relationship-map.tsx`, `lib/schema-graph.ts` |
| Data export — CSV, JSON, SQL, HTML, Markdown, TXT, XLSX | ✅ | `src/lib/export.ts`, `src/components/data-grid.tsx` (whole-table + selection, gzip, encoding picker, NULL token, saved tasks) |
| Connection-level sub-tabs (Tables/Schemas/Query History/Details/Settings) | ✅ Phase 1 | `src/components/workspace-overview/{tables,schemas,query-history,details,settings}-tab.tsx` |
| Connection-level settings page | 🟡 | Sidebar gear-icon view + driver options end-to-end (ADR-0006); TLS modes, keepalive, and staged Test Connection on the form (ADR-0006) — the Settings tab is still a read-only mirror, see § 1 below |

---

## Postgres feature gap vs. DBeaver

Grouped by area. ❌ = absent, 🟡 = partial, ✅ = parity.

### 1. Connection-level navigation — ✅ Phase 1
- ✅ "Tables" tab — flat searchable list (degrades stats columns on non-PG)
- ✅ "Schemas" tab — per-schema table/view/matview counts + size (PG-only)
- ✅ "Query History" tab — current-connection-scoped view with search + status filters; cap raised to 2000 entries
- ✅ "Details" tab — server version, encoding, locale, timezone, `pg_settings` catalogue with modified-only filter, installed extensions (PG-only)
- 🟡 "Settings" tab — read-only mirror of the connection's configured fields (including the driver knobs) + Edit dialog launcher. Driver options are complete end-to-end (ADR-0006): `PgDriverOptions` on the connection record, the Advanced-expander form in `<ConnectionForm>`, SET-statement plumbing for `statement_timeout`, `idle_in_transaction_session_timeout`, `search_path`, `ROLE`, and a bounded initial handshake for `connect_timeout_ms`. SSH tunnel shipped separately (ADR-0006). TCP keepalive applies to dedicated sessions, metadata, administration and writes. Transport security is on the form too: libpq TLS modes with certificate paths, and Test Connection as a per-stage diagnosis (tunnel → DNS → TCP → TLS → authentication → database) available in edit mode.

### 2. Schema relationship map
- ✅ Cardinality notation (Crow's Foot)
- ✅ Column-level edge anchors with FK-column labels
- ✅ Persistent drag positions ("keep layout")
- ✅ Attribute display modes (All / Keys-only / None; toggles for types, NULL, comments)
- ✅ Image export (PNG / SVG)
- ❌ Virtual / user-drawn relationships
- ❌ Notes / annotations on canvas
- ❌ Multi-schema / custom-pick diagrams
- ✅ Routing choice (bezier vs orthogonal)

Deferred schema-map items are tracked in [GitHub issue #17](https://github.com/imran-vz/dbunk/issues/17).

### 3. Object types in navigator
Today: schemas → tables + views + the items below.

- ✅ Materialized views (+ refresh action via `refresh_materialized_view`)
- ✅ Foreign tables
- ✅ Functions, procedures, aggregate functions (open with `pg_get_functiondef`)
- ✅ Sequences — browse + per-item actions (Inspect, Advance via `nextval`, Set value, Restart from) via sidebar dropdown
- ✅ Custom types, domains
- ✅ Event triggers
- ✅ Extensions (browse + open definition; install/drop UI not wired)
- ✅ Per-table sub-nodes: Triggers, Rules, Policies, Partitions, Dependencies, References
- ✅ Database-level: Roles / users, Tablespaces

### 4. Administration tools
- ✅ Session Manager — `pg_stat_activity` with terminate/cancel (`admin-tab.tsx`)
- ✅ Lock Manager — `pg_locks` with blocker/blocked chains
- ✅ Pending transactions view
- ✅ VACUUM / ANALYZE / REINDEX as table-header actions (`run_pg_maintenance`)
- 🟡 Deeper database statistics — cache-hit, idle-in-transaction, basic metrics shipped; size growth and slow-query digest are still pending

### 5. SQL editor depth
- ✅ Basic SQL completion (`src/lib/sql-completions.ts`)
- ✅ EXPLAIN / EXPLAIN ANALYZE plan visualizer (tree + cost, JSON + text)
- ✅ SQL templates / snippets library (toolbar dropdown)
- 🟡 Bind variables — `:name` values are substituted into the SQL text as literals (`src/lib/bind-variables.ts`); the match is not string-, comment-, or slice-aware. The backend for driver-bound parameters is built in [Plan 023](https://github.com/imran-vz/dbunk/blob/3e66b65537bbddc18232d8726fb2989b8650c406/plans/023-query-session-bound-parameters-and-row-limit.md) (dark, done at `645417c`); the editor switches over in a later activation plan.
- ✅ Native PL/pgSQL debugger with breakpoints, stepping and variable inspection via pldbgapi
- ❌ Visual query builder
- ✅ SQL formatting (Format toolbar button + Cmd/Ctrl+Shift+F via `sql-formatter`)

### 6. Data export
Have: per-table or selection export through the data grid.

- ✅ Whole-table export (paginates `load_table_data`)
- ✅ SQL INSERTs export
- ✅ DDL export — table, schema, or database (`export_ddl`)
- ✅ HTML / Markdown / TXT
- ✅ XLSX (Excel) — hand-rolled single-sheet writer
- ✅ Native XML with explicit nulls
- ✅ Parquet with nullable text columns and Snappy compression
- ✅ Table-to-table copy (`copy_table_rows` over `import_rows`)
- ✅ Save export config as re-runnable task (`export-tasks.ts`)
- ✅ File-backed PostgreSQL backup/restore: typed cancellable jobs, safe archive publication, restore policy, teardown fencing, global and table-context UI, native file selection, restore review and session job history (Plans 018–019, completed at `ab33968`).
- ✅ Bounded PostgreSQL CSV import/export: Plan 020 completed at `7745946`, confirmed by Imran on 2026-09-05. Table Transfer sub-tab (A), native streaming, progress, cancellation, CSV settings, mapping and safe file publication. UTF-8 CSV only; this does not establish full transfer parity.
- ✅ Whole-table ZIP export splits at 10,000, 100,000 or 1,000,000 rows per part. Text exports also support gzip.

### 7. Data import
Have: CSV / XLSX import wizard with column mapping.

- ✅ CSV → existing table with column-mapping wizard
- ✅ XLSX → table (native parser with sheet selection; buffered import)
- ✅ Native XML, JSON arrays, JSON Lines and flat Parquet → table
- 🟡 Header detection and date-format configuration: XLSX supports sheet selection. Plan 020 adds explicit CSV header/dialect/NULL settings with ISO dates and UTC; richer date/locale controls remain pending.
- ✅ PostgreSQL CSV uses bounded file-backed COPY jobs (Plan 020, `7745946`). XLSX and other engines retain their buffered paths.

### 8. Other Postgres-shaped tooling
- ✅ [Create table](docs/CONNECTIONS.md#creating-a-table) opens a column grid on all six tabular engines. The [offline generator](backend/src/backend/structure_diff/create.rs) validates the draft and opens the statement in a new query tab.
- 🟡 Schema editor and change diff ([Plan 033](plans/033-schema-editor-and-diff.md), ADR-0016) — in-place table structure edits on PostgreSQL, MySQL and SQLite with a structural diff, impact notes and the exact SQL, applied through the safety gate. Backend complete with unit tests and live round trips covering each operation kind (PostgreSQL 16, MySQL 8.4, SQLite files); native editor and review written but not yet built (pending `just check-native` and a `just dev-native` pass on main). Open: MariaDB live coverage, cancellation during apply, MySQL/SQLite draft persistence, and phase 4 (create/drop table, definition diff, Copy SQL).
- ✅ Function / procedure editor — typed reviewed create and edit flows in the navigator and Object Viewer
- ✅ Permissions / GRANT editor — typed reviewed Structure and Specialized flows
- ✅ Row-Level Security policies UI — typed reviewed Structure and Specialized flows
- ✅ Index creation UI — Structure and Specialized panels queue typed reviewed operations
- ✅ Cross-table FK creation UI — Structure and Specialized panels queue typed reviewed operations
- ✅ Trigger creation UI — typed reviewed Structure and Specialized flows
- ✅ Postgres `array` cell editor — list editor in the data grid; writes a PG array literal back into pending edits
- ✅ `json` / `jsonb` tree editor — modal editor with `JSON.parse` validation + Pretty print; writes into pending edits
- ✅ PostGIS / geometry visualization — WKT modal editor with sanity validation; writes into pending edits
- 🟡 Schema compare: bounded read-only PostgreSQL 16 ordinary-table comparison backend completed in [Plan 021](https://github.com/imran-vz/dbunk/blob/9312b41ab2d2c92f48b54d2b3229332bf74641a2/plans/021-bounded-postgres-schema-comparison.md) at `9312b41`. [Plan 022](https://github.com/imran-vz/dbunk/blob/db2dae24c504248d62f15f772bf82e4c8d1f5ff2/plans/022-postgres-schema-comparison-activation.md), completed at `db2dae2`, adds the Object inspector (mock A) workbench surface: a PostgreSQL-only Schema compare rail item with explicit source/target endpoints, paged object and field inspection, lazy value chunks, coverage metadata and session job controls. Frontend checks pass and the native fixture and WebView memory gate ran on 2026-10-01 (macOS, debug native build). Wider object coverage and migration SQL follow separately.
- 🟡 Data comparison in the native app supports retained results and complete CSV, TSV, JSON, JSON Lines, XML, Parquet and single-sheet XLSX files. Whole-table pins support reviewed inserts across connections, including new, changed and missing rows. Conflicting values and deletes require explicit edits.
- ✅ Mock data generator (column-aware INSERTs from real `tableStructure`)
- 🟡 Varied seed data (ADR-0014, "Seed data variety"): length ranges per column, libphonenumber-valid phones, multi-locale names and addresses, long text; fictional-safe by default. Phases: (1) ✅ fix length/precision/enum bugs, (2) ✅ length-targeted name, email, username, word and prose generators with per-row personas, eight locales and the in-repo data pipeline (`tools/seed-data/build.py`), (3) ✅ libphonenumber-backed phones (fiction-only ranges for US/UK/DE/FR), coherent per-row addresses from GeoNames and libaddressinput, length-aware companies and URLs, (4) ✅ native per-column length ranges, run-level locales and realism, and a database-free preview of sample values, (5) ✅ native MySQL (InnoDB) and SQLite seeding with the same review, single-transaction, cancellation and recovery guarantees.

---

## Queued work

Feature-scope items not covered by the gap sections above (absorbed from the
retired `docs/PENDING_TASKS.md`; deep detail lived in [`designs/FOLLOWUPS.md`](https://github.com/imran-vz/dbunk/blob/40f5b86ad687c078e0832e5228411601216f81b8/designs/FOLLOWUPS.md)
and the ADRs cited). Treat each bullet as the seed for its own design pass.

### Postgres / relational

- **Default-value tagged-union, remaining engines** — PostgreSQL delivered
  the tagged `PgDefaultValue` (Literal/Expression) in Plan 015, and the
  Plan 033 schema editor carries a tagged default for MySQL and SQLite; the
  ClickHouse column path still runs defaults
  through the `formatDefault` bareword-whitelist heuristic in
  `src/lib/ddl/shared.ts`.
- **Connection Settings tab expansion** — `settings-tab.tsx` is a read-only
  mirror; expand it to edit the driver/session knobs the connection form
  already exposes (ADR-0006).
- **Visual query builder** remains open. The native editor supports SQL completion and EXPLAIN.

### Redis Tier 2 + cross-cutting

- **Key tabs** keep the selected database and exact key bytes, including binary and empty keys, when the console switches databases.
- **Redis topology** now supports separate Sentinel credentials, failover without replay, slot-aware routing and cluster scans.
- **Module viewers** include RedisTimeSeries, RedisBloom and Redis Search index inspection with paged document IDs, bounded aggregate queries and autocomplete.
- **Advanced tab kinds** — Transaction Builder, Lua / Redis Functions
  scripting, MONITOR capture; parameter substitution for saved commands;
  non-string multi-key compare.
- **Geo static-map rendering.**

### Integrations

- **Built-in MCP server** — let MCP clients (Claude Code, Claude Desktop,
  editors) use dbunk's saved connections, so credentials, SSH tunnels and TLS
  settings stay in dbunk and never reach the client. Start read-only: list
  connections, browse schemas and objects, describe tables, run bounded
  queries with row and time limits. Every tool call goes through the backend
  safety policy (ADR-0004): write tools are off by default, enabled per
  connection, never on Production or read-only connections, and audited.
  Open questions for the design pass: transport (stdio launched by the app vs.
  local HTTP with a per-client token), whether the server needs the app
  running and the credential store unlocked, a per-connection opt-in, and
  showing active MCP sessions in the UI so the user can revoke them. Needs its
  own ADR.

### Cross-cutting UX

- **Empty / loading / error state polish** — surface-specific empty states,
  skeleton loaders, inline error + retry on every data-bound view.
- **Query editor transaction status for other engines** — PostgreSQL query
  tabs have server-derived transaction state with commit/rollback controls
  (Plan 002, `src/components/query-editor/transaction-controls.tsx`). Other
  engines still have none.
- **Reserved store slices** — `keyvalue-pubsub.ts` (no-op until Pub/Sub
  auto-reconnect) and parts of `keyvalue-workspace.ts` (watched keys,
  per-session DB switcher) are documented placeholders awaiting their
  features.

### Native window acceptance follow-ups

Found during the Plan 031 Step 5 / Plan 032 window run on 2026-10-11 and left
open; the blocking defects from that run were fixed with it.

- **Keyboard checks**. Retest Tab and Shift-Tab through the visible form controls in page order, including fields below the fold. Check Enter in Open table, Rename and Unlock credentials with and without marked input.
- **Table grid polish (Plan 032)** — hiding a column in the Columns popover
  moves it to the bottom of the list, so the item under the pointer changes.
  The outcome-unknown strip says "refresh, then Mark resolved" but Mark
  resolved is enabled before a refresh (safe: it forces new analysis and
  review, and the UPDATE is guarded). The inline cell editor shows IME
  composition without the marked-text underline.
- **Engine surfaces**. MySQL expands the default database and opens table or view structure with Shift-Enter. ClickHouse shows the current sort and aligns numeric columns, including wrapped scalar types. Recheck narrow project labels and VoiceOver navigation on macOS.
- **Not exercised in that run** — VoiceOver (deferred), Reduce motion, SSH
  tunnels, ClickHouse/MySQL TLS, real ClickHouse cancel (`KILL QUERY`).

## Phased implementation

The gap above is sequenced into ten phases in [`docs/design/PHASES.md`](docs/design/PHASES.md). Each phase is a discrete deliverable that gets planned individually before it ships. Phases 1–4 cover the user-facing pain points that motivated this roadmap (dead overview tabs, weak schema map, missing import/export).
