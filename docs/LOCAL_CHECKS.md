# Local verification

Automated CI is disabled for this project. There are no self-hosted runner
requirements. Run the applicable checks on the device where development happens,
before opening or merging a pull request. Keep the existing checks and tests;
removing CI does not waive verification.

Run from the repository root:

```sh
just fmt
just lint
just test
# Native app checks require macOS and the pinned Rust toolchain.
just check-native
# For a full backend + native gate:
just check-all
```

Use the owned fixtures and native verification commands in `justfile` for changes involving databases, live integration, packaging, or UI behaviour. Never substitute a production database. The tag-triggered Release workflow is separate from CI and remains available.

Record the commands run and their results in the pull request. State any skipped
checks, unavailable fixtures, or untested platforms explicitly.

## Create-table grid

On macOS, run the grid in two offscreen GPUI windows with a synthetic PostgreSQL target. This checks keyboard focus, validation, scrolling and the SQL draft. It opens no saved profile or database. To save PNGs, set `DBUNK_DESIGNER_SCREENSHOTS` to an existing empty directory.

```sh
cd apps/native
cargo +1.98.1 run --locked --features headless-verification -- --check-designer
```

## Connection import and project scan

On macOS, run smart paste and the project scan in offscreen GPUI windows. The check writes a sample project with made-up credentials to a temporary directory, creates a new general profile there with plain SQLite credential storage, imports provider strings into the connection form and adds the scanned connections. It opens no saved profile, Keychain item or database, and removes its directory on exit. To save PNGs, set `DBUNK_IMPORT_SCREENSHOTS` to an existing empty directory.

```sh
cd apps/native
cargo +1.98.1 run --locked --features headless-verification -- --check-connection-import
```

## Disposable adapter checks

These checks create new databases. Use them only with explicit permission to run local fixtures. They require local Docker, Python 3.10 or newer and OpenSSL. The driver probe creates a temporary profile for each case. It never opens the app or accepts a saved database URL.

```bash
cargo build --manifest-path backend/Cargo.toml --features isolated-profile --example adapter_probe
python3 tools/native/adapter_fixtures.py
```

Pass fixture names to narrow the run, for example `postgres-tls redis-tls clickhouse-tls`. SQL Server Developer is opt-in. After accepting [Microsoft’s license terms](https://go.microsoft.com/fwlink/?linkid=857698), include `--accept-sql-server-eula` to enable it. Its Linux image uses amd64 and needs emulation on Apple Silicon.

Each fixture publishes random ports on IPv4 loopback and uses new container storage. The runner removes its containers and anonymous volumes on exit. Downloaded images stay in Docker's cache. After a forced termination, inspect `docker ps -a --filter label=dbunk.adapter-test` and confirm ownership before removing anything. The Redis Cluster fixtures check one and three primaries. The latter checks key placement on separate servers. Synthetic protocol tests cover redirects. The `sqlite` case runs SQLite and SQLCipher against new files and needs no Docker server. PostgreSQL, MySQL and Redis use temporary Unix sockets forwarding to their disposable servers to test transport. Peer authentication needs a separate check. The `cassandra-auth` case creates a password-authenticated role inside its disposable cluster.

The `mariadb` case switches the fixture account to Ed25519 and tries an incorrect password before the normal session tests. The `mysql` case checks RSA key retrieval on fresh caching SHA-2 and SHA-256 accounts. It refuses login with retrieval blocked, loads the server's public key from the disposable container and checks the saved digest after changing the file. No server private key is copied.

The `redis-cluster` case advertises a reserved port. The driver has to use the configured mapping to reach the real primary. Both primary addresses in `sentinel` also use separate mappings. After a primary change, the runner verifies that the withheld write reached neither server.

MySQL and MariaDB interrupt both a standalone SLEEP and a SELECT that sleeps in its predicate. Both must report cancellation. The next query must succeed on the same session. Redis Stack runs a parameterized aggregate with count and sum, looks up a suggestion and measures a JSON document. ClickHouse TCP checks sparse and dense distinct counts, register counts, argMin and argMax, weighted and bitwise states, nullable aggregates and statistical moments. Each query includes a trailing scalar to check that the decoder stops at the next column.

Generated CREATE TABLE drafts run against all six table engines. PostgreSQL checks a generated identity and a quoted default. The other five use the new tables for their grid checks.

The grid probes execute reviewed inserts, distinct updates per row and deletes. SQLite and SQLCipher compare two snapshots, refuse a mismatched selection and restore five rows in reverse selection order while preserving an unrelated row. A stale second row must roll back the first SQL Server write. Cassandra keeps its confirmed first row. Redis checks ordered stream fields, duplicate names, generated IDs, expiry and stale appends. SQLite and SQLCipher read a workbook created by the retained-result exporter and verify its Unicode data after a reviewed insert. Large-file tests import 10,001 rows into SQLite, SQLCipher, MySQL, MariaDB and ClickHouse. SQL Server and Cassandra verify smaller imports. SQLite unit tests cover file replacement, cancellation, partial commits, schema drift and damaged review data. SQLite, SQLCipher, MySQL, MariaDB and ClickHouse insert 1,001 rows and verify the exported count. SQLite tests use independent attachment passphrases, including failed authentication. ClickHouse reads back 256-bit integer boundaries, a large decimal and a fractional timestamp before 1970 over HTTP and TCP. Redis Stack checks time-series updates and appends, expiry preservation, stale or deleted data and guarded writes to five probabilistic structures. Cassandra checks nested decimals, frozen tuples, user-defined types and collection keys, including duplicate rejection. SQL Server and Cassandra also exercise a conflict after a confirmed write, generated INSERT scripts, column changes and index changes. The TLS probes include a mismatched certificate name. The two PostgreSQL fixtures check Allow when plaintext succeeds and when the server rejects it before authentication. Each checks the actual transport in the native diagnosis. The Sentinel probe changes the advertised primary while the first server still accepts writes and checks that the interrupted write reaches neither server.

PostgreSQL streams a 50,001-row table to a ZIP with six Parquet parts, reads the last row by range and imports the archive into a separate table through inspection, column mapping and confirmation. A second transfer pins the imported table and copies it through the same review flow. SQLite and SQLCipher compare two complete reads and review an insertion for a missing key. Each exports a 10,001-row Excel sheet larger than 16 MiB before compression. The probe compares it with a CSV snapshot and imports it through the reviewed grid path. A second Excel reader checks text that looks like a number or formula. MySQL and MariaDB check Latin-1 and Shift JIS conversion, including lossless editor and grid round trips and refusal of unrepresentable text. Cassandra verifies a peer-specific TLS name on the initial socket and refuses an incorrect one even when the shared name is valid.

The Redis checks distinguish binary keys, literal escape sequences and empty names. They edit strings, hash fields, lists, sets and sorted-set scores, then check the exact expiry and try a stale review. The standalone TCP and Unix socket probes confirm RESP3 and RESP2 respectively with `CLIENT INFO`. Each checks a shifted list, a set member collision and a deleted key. It reads 405 entries from each of four collection types, checks an edit on the second list page and splits long strings across a UTF-8 character and binary bytes. A second writer sets a field expiry after review. Redis Stack 7.4 must refuse the edit. The `redis8` fixture must update the field and preserve the exact deadline.

Table probes compare a source and destination, then check the proposed column addition against the disposable catalog. PostgreSQL previews a change from numeric(10,2) to numeric(18,4) and a compound CHECK. SQL Server applies the corresponding decimal change and reads back the resulting type. Cassandra applies a static column and a storage-attached index in a second disposable keyspace, then checks that another comparison suggests no remaining changes. SQLite and SQLCipher export 10,001 rows, compare a changed gzip export against the original CSV and convert it into a script for a new in-memory database. The grid probe also reviews and applies five selected records from that gzip file. The Redis Stack fixture checks reviewed JSON changes, expiry preservation, a stale document conflict, the latest time-series sample, Bloom filter inserts and count-min sketch totals. Azure VM metadata uses a simulated endpoint in tests. No Azure or Kerberos account is required.

ClickHouse TCP reads nested collections, JSON and microsecond timestamps from shared Dynamic storage. Aggregate tests put a sentinel number after sampled, distinct, nested, Top-K and quantile states so a wrong byte count fails the probe. Top-K cases include weighted and conditional inputs, nullable keys, empty groups and compound keys. Redis Search creates a disposable index and checks sort order across parameterized pages. Redis Stack checks weighted Top-K increments, displacement and stale expiry checks and time-series backfill under retention and IGNORE rules, including a stale write. SQLCipher tests copy a version 3 database into a file with a different page size, hash, salt and plaintext header.

Schema probes check index and constraint previews against disposable catalogs. PostgreSQL also checks a selected foreign key across two temporary schemas. A loopback SQL Server Browser responder verifies address pinning and TLS name selection. A separate test checks the SSH endpoint rewrite with a local keystore. Neither check requires a real bastion or Kerberos ticket. The direct JDBC test reads back 14 encrypted numeric and temporal fields, including the maximum scaled decimal magnitude supported by the driver, a millisecond time and two timestamps with seven fractional digits. It rejects a synthetic Entra token on an ordinary Developer server and uses a local Java keystore to answer the actual vault-provider callbacks. It never contacts Key Vault or HGS.

The `postgres-debug` case downloads the PostgreSQL 18 debugger package inside a disposable Debian container. Two sessions test listening, hitting a breakpoint, inspecting source and variables, stepping and completing the target. For a relocatable extension the fixture uses a quoted schema name and a decoy public function. It checks that a conflicting temporary relation cannot shadow debugger types, that the search path is restored and that a moved extension invalidates the listener. It does not install extensions on the host. The SQLite fixture compiles a small local extension using `cc` and loads it by digest on plain and encrypted connections.

### Relational helper checks

With permission to create disposable databases, run `python3 tools/native/adapter_fixtures.py --relational-helpers`. This builds the Rust test executable and runs the PostgreSQL, MySQL, MariaDB and ClickHouse helper tests. Append names such as `postgres-mtls mysql-tls` for a narrower run.

PostgreSQL checks direct TLS with SCRAM channel binding, schema snapshots, DDL round trips, a composite foreign key, trigger and policy metadata, seeding, typed writes and COPY. The table copy preserves explicit identity values, lets PostgreSQL compute generated columns and leaves the destination sequence unchanged. MySQL checks strict mode, InnoDB, no-op updates and refusal of ambiguous identities. A duplicate on a later page must roll back all earlier pages for transactional destinations. ClickHouse copies 10,002 rows to SQLite over HTTP and native TCP using a read-only account with SELECT access to the fixture table. The checks count literal NULL strings, SQL nulls and Unicode values separately. The normal SQLite tests cover the same rollback and distinguish text, binary and numeric values in encrypted table pins.

### Reviewed grid writes

The SQLite, MySQL, MariaDB and SQL Server probes check that a duplicate key on a later page leaves no rows from earlier pages. The SQL Server probe also checks the transaction boundaries on both review pages. Cassandra checks a composite partition key and a rejected conditional batch with multiple conflicts. Redis 7 and 8 use disposable ACL users without scripting to exercise watched edits and stale reviews.

### Transport and authentication fixtures

The MySQL probe checks the server-reported TLS 1.2 version on a connection capped at 1.2. Redis and SQL Server 2022 reject TLS 1.3-only clients on their 1.2-only fixtures, including the SQL Server Java helper. ClickHouse HTTPS and native TCP use a TLS 1.3 minimum. Direct Cassandra connections use a TLS 1.2 ceiling. The bundle fixture accepts only TLS 1.2 connections at both the metadata and proxy endpoints after negotiation, with both versions enabled on the server.

MySQL verified TLS fixtures enable the optional clear-password plugin on a normal MySQL account. The server uses its normal authentication method. This checks TLS policy and connection setup. An authentication switch from an IAM or external identity provider still needs deployment testing.

The `postgres-mtls`, `mysql-mtls`, `clickhouse-mtls`, `cassandra-mtls` and `redis-tls` cases require client certificates. Each probe first connects without the identity and expects rejection. It then tests the configured certificate and key. PostgreSQL also checks a plaintext-first connection with a client certificate on the TLS fallback. The PostgreSQL TLS fixtures test direct negotiation with SCRAM channel binding. A local TLS peer that omits PostgreSQL ALPN must receive no login data. PostgreSQL rejects a TLS 1.2 ceiling against a TLS 1.3 server and reconnects with compatible saved bounds. ClickHouse checks HTTP gzip and native TCP LZ4 and Zstd. It reads sum and Top-K states as final values over HTTP and as serialized hex over TCP, then compares exported CSV against each grid result. A three-second sleep must stop on the configured 400 ms query deadline.

SQL Server verifies the workstation name, the server's negotiated packet size and an 18,000-byte value spanning multiple packets. The timeout probe interrupts a three-second WAITFOR and checks that the driver retires the session.

- The MySQL fixture creates a second temporary server with global read-only mode enabled. It checks target selection, a missing match and a rejected login. The alternate-host fixture reads back seeded rows after the reviewed job retires the grid session. No replication is configured.
- The SQL Server 2022 TLS fixture tests a custom CA bundle and Always Encrypted using a new database, RSA keystore and disposable credentials. It needs macOS, a local JDK 17 or newer and the [pinned JDBC package](../backend/vendor/mssql-jdbc/DBUNK.md). The separate SQL Server 2025 fixture requires TDS 8 and checks the server-reported protocol and encryption status. Both require the SQL Server license opt-in above.
- The Cassandra authentication fixture adds a local HTTPS discovery endpoint and a mutual TLS proxy. It requires the node UUID as SNI and forwards to the disposable Cassandra server. Changing the ZIP after saving must prevent reuse of the saved token. This simulates the bundle protocol without contacting Astra.
- PostgreSQL password-file probes use per-fixture temporary files and test successful lookup, removal and missing matches. The PostgreSQL Kerberos tests use synthetic authentication, wrapped startup and cancellation records, including failed and incomplete exchanges. They never access an existing ticket cache. A real realm, KDC and certificate policy require a separate environment.
