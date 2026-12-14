# Connection settings

Choose an engine before entering credentials. Test opens a short-lived connection. Save records the settings and uses the profile's credential store. Changing a host, fallback list, identity, TLS policy or route can require the password again. Keep passwords and tokens out of free-form settings.

Use server-side permissions for read-only access. Review a write before applying it. If you stop a query or lose the connection during a write, check the server before retrying.

## TLS versions

Each network engine has **Minimum TLS** and **Maximum TLS** fields. Leave both blank for the driver defaults. Set both to the same version to require it. An incompatible server fails during the handshake.

MySQL, ClickHouse, Redis, Cassandra and SQL Server accept `1.2`, `1.3`, `TLSv1.2` and `TLSv1.3`. Choose verified TLS first. MySQL accepts Verify CA or Verify identity. The connection importer recognizes `tlsMinVersion` and `tlsMaxVersion`, for example `rediss://cache.example/0?tlsMinVersion=1.3`. These are dbunk import options. Cassandra applies them to both bundle discovery and the data connection. SQL Server applies the same range to the Java helper, including HGS requests. PostgreSQL uses the libpq names described below.

## Importing a connection

On a new connection, choose **Import connection string**. Import reads clipboard text, selects the matching engine and fills the form. A single `.env` line such as `DATABASE_URL="postgres://…"` is read as its value. Review the host, credentials, TLS settings and read-only switch before testing or saving. Unknown or conflicting options stop the import. It never starts a sign-in process.

| Engine | Example without credentials |
|---|---|
| MySQL | `mysql://db.example/orders?ssl-mode=verify-identity` |
| SQLite | `file:/tmp/data.sqlite?mode=ro` |
| ClickHouse | `clickhouse+https://db.example:8443/default?session=1` |
| Redis | `rediss+cluster://cache-a.example,cache-b.example/0?protocol=3` |
| SQL Server | `Server=tcp:db.example,1433;Initial Catalog=orders;Encrypt=True;TrustServerCertificate=False` |
| Cassandra | `cassandras://node-a.example,node-b.example/orders?localDC=dc1&pageSize=500` |

SQL Server accepts ADO.NET and JDBC syntax. MySQL also accepts MariaDB URLs. ClickHouse uses `clickhouse` and `clickhouses` for TCP, `clickhouse+http` and `clickhouse+https` for HTTP. [ClickHouse JDBC](https://clickhouse.com/docs/integrations/language-clients/java/jdbc) defaults to HTTP. Use `jdbc:clickhouse:https://db.example:8443/default` for HTTPS. In a URI, percent-encode delimiters inside usernames and passwords. Clear the clipboard after importing secrets.

### Hosted providers

Import recognizes a hosted provider from the host name. It does not contact the provider. The form shows the provider under the host, and an empty or default name becomes the provider's name.

| Provider | What import adjusts |
|---|---|
| Supabase | A shared pooler URL on port 6543 is the transaction pooler. Import fills port 5432 on the same host, which is the session pooler for the same database. A dedicated pooler URL (`db.<ref>.supabase.co:6543`) is kept, with a warning, because its direct port needs IPv6. Without `sslmode`, a shared pooler host is set to Verify full. |
| AWS RDS and Aurora | Without `sslmode`, TLS is set to Verify full in commercial regions. |
| Neon | A `-pooler` host is replaced by the direct endpoint for the same database. Without `sslmode`, TLS is set to Verify full. |
| PlanetScale | A PostgreSQL URL on port 6432 is PgBouncer. Import fills port 5432 on the same host, which is the direct port. Without `sslmode`, TLS is set to Verify full. |
| Azure PostgreSQL | Without `sslmode`, TLS is set to Verify full. |
| Other recognized PostgreSQL providers | Without `sslmode`, TLS is set to Require. Providers that sign with their own authority need its root certificate for verification. |
| Fly `.flycast`, Railway `.railway.internal`, Render internal names | Import warns that the address resolves only inside the provider's network. |

#### Bundled provider roots

Supabase and AWS RDS sign server certificates with their own authority, which the system trust store does not include. dbunk ships the Supabase Root 2021 CA and the AWS RDS global bundle for commercial regions, so PostgreSQL connections to those providers verify with no root certificate file.

- A bundled root is trusted only for server names under that provider's domain (`*.supabase.co`, `*.supabase.com`, `*.rds.amazonaws.com`). It joins the system roots and never applies to another host.
- A root certificate chosen in the form takes the place of the bundled one.
- AWS GovCloud, China and European Sovereign Cloud use other authorities. Choose their bundle as the root certificate.
- MySQL and SQL Server on RDS still need the AWS bundle chosen as the root certificate.
- A direct Supabase host (`db.<ref>.supabase.co`) imports as Require. Choose Verify full to check it against the bundled root.

A transaction pooler drops session settings, prepared statements and locks between statements, so use a session endpoint for a SQL client. Change the host or port back if you need the pooled route. Import never lowers a TLS mode already chosen in the form.

`prisma://` and `prisma+postgres://` URLs carry a Prisma Accelerate API key, not a database address. Copy the direct TCP connection string from the Prisma Console. Turso (`libsql://`) and MongoDB URLs are not supported.

### Scanning a project folder

Choose **Scan folder…** on a new connection, or **Connections > Scan project folder…**. Select a folder. dbunk reads files whose names start with `.env` in that folder, in its `prisma` folder and in each package directly under `apps` and `packages`. This covers the file `vercel env pull` writes. It skips example and template files, symbolic links and files over 256 KiB. It reads each file once, expands no variables and changes nothing.

Each database URL becomes a row. Select the rows to add, set the environment and read-only switch, then choose **Add connections**.

- Several variables for one database, such as `DATABASE_URL`, `DATABASE_URL_UNPOOLED` and `POSTGRES_PRISMA_URL`, become one row. The direct or session route is kept and the others are marked Duplicate. Supabase keeps the session pooler over the direct address, which needs IPv6.
- The environment comes from the file name: `.env.production` is Production, `.env.staging` and `.env.preview` are Staging, `.env.test` is Test. Production rows start read-only.
- Private addresses are listed but not selected.
- A value built from other variables (`${…}`), an Accelerate URL or an unreadable option is listed as Not supported with the reason.
- Local key, certificate and password file paths in a value are ignored. A project file is not consent to read them.

New connections join the project shown in the sidebar and store passwords like any saved connection. A scan lists at most 64 databases from 64 files.

## PostgreSQL

Use **Import connection string** on a new connection. It accepts PostgreSQL URIs, compatible JDBC URLs such as `jdbc:postgresql://db.example/reports?ssl=true` and libpq keyword strings such as `host=db.example dbname='daily reports' sslmode=verify-full`. JDBC `ssl=true` requires certificate and hostname verification. For a named service, enter the service name and choose **Import service file**. The file picker reads one named section from a local UTF-8 file up to 1 MiB. For example, a service called `reporting` can use these settings.

```ini
[reporting]
host=pg-a.example,pg-b.example
port=5432,5433
dbname=reports
user=reader
sslmode=verify-full
sslrootcert=/absolute/path/to/ca.pem
channel_binding=require
target_session_attrs=read-write
load_balance_hosts=random
application_name=dbunk
connect_timeout=8
```

The importer maps supported startup settings to the form, including statement, lock and idle transaction timeouts, time zone, search path, application name and read-only mode. The driver applies these settings after login. Unsupported startup flags and conflicting credentials stop the import.

For SCRAM-only imports, combine `require_auth=scram-sha-256` with `channel_binding=require`. Backup and restore pass the binding policy directly to libpq. Older tools that cannot enforce the setting will refuse the connection. For `require_auth=gss`, choose Kerberos before importing. Use a single DNS host and full TLS verification.

Service timeouts use seconds. The form uses milliseconds. Test Connection shares the login timeout between SSH and the database, up to two minutes. Background health checks use at most five seconds. Review the imported fields before connecting. The importer does not follow includes or read credentials from a file during import. In the form, alternate hosts without a port inherit the primary port. Use brackets around an IPv6 address when specifying a port.

For TCP keepalives, enter `1` to enable probes or `0` to disable them. Idle time and retry interval use seconds. Probe count is the number of unanswered probes. Leave all four fields blank for the system defaults. The URI, service and keyword importers accept `keepalives`, `keepalives_idle`, `keepalives_interval` and `keepalives_count`. A JDBC URL can use `tcpKeepAlive=true` or `false`. Remove timers and counts when disabling probes. Local sockets ignore TCP settings.

To use an explicit [PostgreSQL password file](https://www.postgresql.org/docs/current/libpq-pgpass.html), choose **Use password file** and select the file. A pasted `passfile` path needs this selection before testing or saving. The app uses the first matching host, port, database and user entry. Put exact entries before wildcards. The file must belong to your user, have mode `0600` or `0400` and be a regular file up to 1 MiB. Symlinks are refused. A Unix socket entry matches the configured directory or a wildcard.

Saving this mode removes the stored login password. A missing file or match stops that login. No ambient file is consulted. Use a dedicated PostgreSQL connection without SSH, a simultaneous Kerberos ticket or an inline password. Backup and restore require TCP with this option. SQLx reads with password files, alternate hosts or a role preference use a fresh login. The driver checks the selected server before applying session settings.

Use the absolute socket directory as Host for a local Unix socket. Choose **Disable** and remove TLS fields, SSH and alternate hosts. Port selects the socket filename.

For direct TCP, the dedicated driver can try another host after a DNS or TCP failure or a successful login to a server that does not match the requested target. TLS and authentication errors stop the search. Choose `any`, `read-write`, `read-only`, `primary`, `standby` or `prefer-standby`. Random order shuffles the candidates before connecting. This selection never replays a user query. Backup and restore pin one endpoint for the job. Pooled operations that cannot enforce a setting refuse it.

To pin the TLS protocol, set **Minimum TLS** or **Maximum TLS** to `TLSv1.2` or `TLSv1.3`. For example, `postgresql://db.example/orders?sslmode=verify-full&ssl_min_protocol_version=TLSv1.3` requires TLS 1.3. Both fields accept the same value. PostgreSQL profiles with bounds require Require, Verify CA or Verify full. A server outside the range fails the connection. The same bounds apply during diagnosis, alternate-host login and backup or restore. Named services and URIs accept the [libpq names](https://www.postgresql.org/docs/current/libpq-connect.html#LIBPQ-CONNECT-SSL-MIN-PROTOCOL-VERSION). The JDBC importer also accepts `sslMinProtocolVersion` and `sslMaxProtocolVersion` as dbunk aliases.

Leave **TLS negotiation** blank for the standard PostgreSQL SSL request. Use `direct` for endpoints that expect TLS immediately, with Require, Verify CA or Verify full. The app requires the server to negotiate [PostgreSQL ALPN](https://www.postgresql.org/docs/current/protocol-flow.html#PROTOCOL-FLOW-SSL) before sending login data. URI, service and libpq imports accept [sslnegotiation](https://www.postgresql.org/docs/current/libpq-connect.html#LIBPQ-CONNECT-SSLNEGOTIATION). JDBC uses `sslNegotiation`. Backup and restore pass the option in the connection string so incompatible clients reject it.

Choose **Allow** only when a deployment requires a plaintext-first connection. Login details may travel without encryption. The dedicated driver retries with mandatory TLS on the same TCP peer only if the first reply is an access rejection (SQLSTATE `28000`). It never retries after a password challenge, an ambiguous disconnect or a query. The TLS retry does not verify server identity. Prefer **Verify full** for authenticated TLS.

This is a narrower fallback than [libpq Allow](https://www.postgresql.org/docs/current/libpq-connect.html#LIBPQ-CONNECT-SSLMODE). Backup and restore pin the transport discovered before starting the tool. Allow can present a client certificate and key only on its encrypted fallback. It can still connect in plaintext and does not verify the server. Use Verify Full to require mutual authentication. Allow rejects root certificates, a TLS name override and required channel binding.

Catalog and relationship reads, administration, DDL, row edits, seeding and COPY use the same PostgreSQL driver as the query editor. A multi-step schema inspection reads one consistent snapshot. If a transaction pooler cannot keep your role, search path or other session settings, use a session-bound endpoint. A failed edit rolls back the other edits in that transaction. If the connection drops during commit, check the destination before retrying.

Channel binding accepts `disable`, `prefer` and `require`. Required binding needs TLS and compatible authentication. Choose **Verify full** to check both trust and identity. Use one endpoint for SSH.

**Kerberos ticket** uses your current macOS ticket on a dedicated connection. Enter your PostgreSQL user, one fully qualified DNS host and the Kerberos service name (usually `postgres`). Leave the password, client certificate, SSH and hostname override empty. Saving in this mode removes the stored password.

By default, Kerberos uses **Verify full** TLS. To use [GSSAPI encryption](https://www.postgresql.org/docs/current/protocol-flow.html#PROTOCOL-FLOW-GSSAPI), select **Use GSS encryption**. This requires mutual authentication and encrypted messages in both directions, including a new encrypted connection for cancellation. A refusal ends the attempt. For imports, select both switches before pasting `gssencmode=require`. Omit `sslmode` or set it to `disable`. For ticket-based backup or restore on macOS, use current patched PostgreSQL 16 or later tools built with GSSAPI. The app requires GSS authentication, disables ticket delegation and keeps the selected encryption policy.

### Debug a PL/pgSQL routine

The server needs [pldebugger](https://github.com/EnterpriseDB/pldebugger) preloaded and the `pldbgapi` extension installed in a schema you can use. The app resolves the extension’s functions on the active session. Grant schema usage and execute privileges on the debugger functions. If the extension moves or you reconnect, start a new listener. The app does not install either. Check that you have permission to debug the routine. Use two session-bound query tabs on the same database and login, both in autocommit mode. A breakpoint pauses the target, which can keep locks open.

1. In the target tab, choose **Query → PL/pgSQL debugger → List routines and target PID**. Note the PID and the routine OID.
2. In a second tab, choose **Listen for routine**, enter both numbers and click **Listen for routine**. Check the returned target and session ID. An empty result means no matching target was armed.
3. Choose **Wait for target** in the debugger tab. Run the routine in the target tab. Execution stops on entry.
4. Use **Step into**, **Step over**, **Variables**, **Call stack** or **Select frame**. **Source lines** numbers the routine body. **Set breakpoint** and **Remove breakpoint** take the routine OID and line number. **Continue** resumes execution.

Keep both tabs connected. The debugger handle lives on the PostgreSQL backend. Reconnects require a new listener. To stop waiting, cancel the query. Check the target tab for the final result, including after the debugger reports that the target disconnected.

## MySQL and MariaDB

Choose TCP or an absolute Unix socket path. Enter alternate TCP hosts as `db-b.example:3307,db-c.example`. A socket and an SSH route cannot be combined. With **Verify identity**, use the DNS name on the certificate even if the TCP route is a local forward. **Preferred** permits plaintext when TLS is unavailable.

MariaDB accounts using [Ed25519](https://mariadb.com/docs/server/reference/plugins/authentication-plugins/authentication-plugin-ed25519) use the regular password field. The server selects the login method.

For a [MySQL SHA-2 password exchange](https://dev.mysql.com/doc/refman/8.4/en/caching-sha2-pluggable-authentication.html) without TLS, choose **Server RSA public key** to provide a trusted PEM file. The driver accepts a 2048 to 4096 bit public key in SubjectPublicKeyInfo or PKCS#1 format. It uses the selected key without asking the server for one. Saving binds the file digest to the profile. After rotation, verify the new file and save the connection again.

**Block RSA key retrieval** prevents the driver from requesting a key when none was supplied. A login that needs a full RSA exchange then fails. Fast authentication can still succeed. Block retrieval is off by default. The importer accepts `allowPublicKeyRetrieval=false` and `serverRSAPublicKeyFile=/path/to/server.pem`. A public key protects only the password exchange. Use **Verify identity** for a verified, encrypted session.

If a server requires the `mysql_clear_password` authentication plugin, choose **Verify identity** and enable **Allow mysql_clear_password**. The plugin sends the password or token to the server inside the encrypted connection. Use it only with a trusted server. The app requires TCP, validates the certificate and hostname, and clears the selection when you switch TLS modes. Enter the token yourself. The app does not generate or refresh it. URL imports cannot enable this option.

Use **Randomize host order** to distribute new connections across candidates. **Target** accepts `any`, `read-only` or `read-write`. For example, `mysql://db1.example,db2.example:3307/orders?load_balance_hosts=random&target_session_attrs=read-only` chooses a server whose global read-only setting is on. Role selection is checked at login. It does not continuously track role changes or enforce permissions.

Authentication or TLS failure stops the search. User statements are never replayed. For routing, use direct TCP without a Unix socket or SSH. Seed jobs remember the reviewed server address and recheck the requested role before writing. If that server is unavailable, review a new seed job. Read-only targets cannot accept seeds. Older pooled operations refuse routing options they cannot enforce.

**Connect timeout** covers the SSH route, host selection, login and startup. Enter 100 to 120,000 milliseconds. The default is 10 seconds. **Statement timeout** uses milliseconds. MySQL applies [max_execution_time](https://dev.mysql.com/doc/refman/8.4/en/server-system-variables.html#sysvar_max_execution_time) to eligible read-only SELECTs. MariaDB uses [max_statement_time](https://mariadb.com/docs/server/ha-and-performance/optimization-and-tuning/system-variables/aborting-statements) in fractional seconds. Set this to zero to disable the server statement limit. Idle, server read and server write timeouts use seconds. They control individual server waits. A complete result transfer can take longer.

For example, `mysql://db.example/orders?connectTimeoutMs=8000&statementTimeoutMs=12500&wait_timeout=600&net_read_timeout=30&net_write_timeout=60`. JDBC imports also accept `connectTimeout` in milliseconds.

Use a matching character set and collation. For example, `latin1` with `latin1_swedish_ci` sets how MySQL evaluates editor expressions. The client and results stay in UTF-8. Legacy profiles require `STRICT_ALL_TABLES` or `STRICT_TRANS_TABLES`. The editor checks non-ASCII characters against the server’s conversion table before running SQL. Grid review checks text against the destination column. The [driver](../backend/src/dispatch/transport.rs) lists supported character sets, including Shift JIS (`sjis`), Big5, GBK, GB18030 and EUC-KR. Support also depends on the server. Each conversion check accepts up to 65,536 distinct non-ASCII characters.

Session settings include a time zone such as `+05:30`, a comma-separated SQL mode such as `STRICT_ALL_TABLES,NO_ENGINE_SUBSTITUTION`, transaction isolation and the InnoDB lock wait in seconds. Some SQL modes restrict visual schema editing. Seed jobs apply their own strict session settings.

## SQLite

Choose an existing absolute path, or turn on **Create new file on save** and type a new path. Creation refuses to overwrite an existing file. If saving the profile fails after file creation, turn off creation before retrying. Enter `:memory:` for a writable temporary database that disappears when the session closes.

For SQLCipher, enter a passphrase or enable **Raw key** and enter 64 hexadecimal digits for a 32-byte key. If you also supply a 16-byte salt, append its 32 hex digits. Switching key formats requires re-entry. Incorrect credentials fail the open. Turning off SQLCipher does not decrypt a file.

Match the original [SQLCipher settings](https://www.zetetic.net/sqlcipher/sqlcipher-api/). Compatibility versions 1 through 4 set defaults. You can override the page size (a power of two from 512 through 65,536), passphrase iteration count, KDF hash and HMAC hash (SHA1, SHA256 or SHA512). Leave overrides blank to use defaults.

For databases with a [plaintext SQLCipher header](https://www.zetetic.net/sqlcipher/sqlcipher-api/#cipher_plaintext_header_size), enter its size in 16-byte blocks and the external 16-byte salt as 32 hex digits. A raw key may include the salt instead. Set **Page HMAC** to `off` only to match a legacy database without page authentication. Leave these fields blank for ordinary encrypted files.

To change encryption, choose **Create new file**, enter the new destination path and choose **Copy from file**. Leave the source key blank for a plaintext source. Encrypted sources use their own passphrase or raw key. The destination uses the current form's SQLCipher settings. With SQLCipher off the copy is unencrypted. This is a logical export. Implicit row IDs can change. The app opens the original read-only, verifies the new database and refuses to overwrite an existing file. It does not save the source key.

Leave **Source cipher options** empty for SQLCipher defaults. To read an older file, enter JSON such as `{"compatibility":3,"pageSize":1024}`. You can also set `rawKey` (enter the key as hex), `kdfIter`, `kdfHash`, `useHmac`, `hmacHash`, `plaintextHeaderSize` and `salt`. Use lowercase hash names such as `sha256`. Keep the key in **Source key**. When importing SQLite URLs, encode literal `?`, `#` and `%` as `%3F`, `%23` and `%25`. Use the actual characters in file paths.

**Attachments** accepts a JSON array of up to ten existing files. Each schema needs a unique name other than `main` or `temp`.

```json
[{"schema":"archive","path":"/absolute/path/archive.sqlite","key":"passphrase"}]
```

Omit `key` or use `main` to inherit the main file's key. Choose `plain` for an unencrypted file or `passphrase` or `raw` for a separate key. Enter all separate keys in **Attachment keys** as a JSON object such as `{"archive":"your passphrase"}`. Keep passwords out of **Attachments**. A blank key field reuses saved values only when all attachment settings match. The app removes the saved key when you remove the attachment. For a live SQLCipher 4 attachment with a nonstandard iteration count, add `"kdfIter":17000` next to `"key":"passphrase"`. Use the file's actual count, between 1 and 10,000,000. All other settings must match SQLCipher 4 defaults.

For legacy formats or custom page sizes, specify a **read-only snapshot**. For example, `{"schema":"legacy","path":"/data/old.db","key":"passphrase","snapshot":{"compatibility":3}}`. The snapshot accepts the source cipher options listed above. For a raw key, set `"key":"raw"` and `"rawKey":true` inside its snapshot settings. Opening the connection makes a private encrypted logical copy. Allow enough temporary disk space for it. Reconnect to see changes in the original file. To edit the original, open it as the main database with its cipher settings.

Read-only sessions open attachments read-only. TLS does not apply to these local files.

### SQLite connection pragmas

Enter comma-separated settings in **Pragmas**, for example `temp_store=memory,recursive_triggers=on,synchronous=full`. SQLite and JDBC URLs accept the same names as query parameters. Settings apply on open, including SQLCipher sessions.

- `automatic_index`, `cache_spill`, `recursive_triggers`, `trusted_schema`, `reverse_unordered_selects` and `cell_size_check` accept `on` or `off`.
- `temp_store` accepts `default`, `file` or `memory`. Set `threads` between 0 and 8. The SQLite build can impose a lower worker limit.
- `synchronous` accepts `off`, `normal`, `full` or `extra`. Turning synchronization off risks corruption after a crash. See [SQLite’s durability guidance](https://www.sqlite.org/pragma.html#pragma_synchronous).
- `analysis_limit` and `wal_autocheckpoint` accept nonnegative integers up to 2,147,483,647. A zero checkpoint threshold disables automatic checkpoints on this connection.

### Trusted SQLite extensions

An extension runs native code with the app's permissions when you test or open the connection. Use only libraries you trust. In **Trusted extensions**, enter a JSON array with an absolute path and the 64 hexadecimal digits of the SHA-256 you verified for each file. You can add `"entryPoint":"sqlite3_extension_init"` to specify an initializer. On macOS, `shasum -a 256 /path/to/library.dylib` prints the file digest.

The app checks up to eight libraries, 64 MiB combined, and loads a private copy of the verified bytes. Libraries that depend on sibling files through relative paths may fail to load. Updating the library requires a new digest. SQLite's SQL `load_extension()` function stays disabled.

## ClickHouse

**Connect timeout** includes routing and the first query. **Query timeout** applies to the editor, confirmed edits and whole-table exports. **Browse timeout** covers catalog reads, table pages and review. Use 100 to 120,000 ms for connecting and 100 to 3,600,000 ms for other operations. Leave fields blank for the built-in limits.

HTTP whole-table transfers use ClickHouse’s escaped tab-separated format. SQL NULL, empty text, literal NULL, infinity and NaN stay distinct. The app checks the default NULL marker on every row and stops if the server changes it. Use native TCP for other NULL markers. For binary strings, select `hex(column)` in the editor.

For **Compression**, choose `gzip` for HTTP or HTTPS, `lz4` or `zstd` for native TCP, or `none` for the default. The native reader checks frame lengths and checksums. Each frame can expand to 16 MiB. A larger result may span many frames.

For example, `clickhouses://db.example/events?compression=lz4&connectTimeoutMs=12000&queryTimeoutMs=45000&browseTimeoutMs=9000`. These client limits are separate from server settings such as `connect_timeout` and `max_execution_time`.

In the query editor, native TCP returns [Top-K](https://clickhouse.com/docs/sql-reference/aggregate-functions/reference/topk) states as JSON. The `counters` array lists each retained key with its count and estimated error. It can contain more than K entries. The `filter` array holds nonzero positions and their values, and `filterSize` gives the original length. Use `finalizeAggregation(column)` for just the result. This also works with `topKWeighted`, `approx_top_k` and `approx_top_sum`.

**Aggregate output** controls how table browsing, pins and whole-table exports read stored `AggregateFunction` columns. Leave it blank or use `state` for the usual driver representation. For opaque states, use `final` to compute the [result of each individual state](https://clickhouse.com/docs/sql-reference/functions/other-functions#finalizeAggregation) or `hex` to keep its serialized bytes as hexadecimal text. For example, add `aggregateOutput=hex` to the import URL. Finalizing each row does not merge states from different rows.

Both conversions need access to `system.columns` and apply to ordinary stored aggregate columns in named tables. The app preserves column names and order. Converted rows are for reading and export. To edit data, use SQL. The setting leaves handwritten queries, `SimpleAggregateFunction` values and dictionaries defined in server configuration alone.

Choose HTTP, HTTPS, native TCP or native TCP with TLS. Use a proxy path only for HTTP or HTTPS. Turn on **Keep HTTP session** for temporary tables and session state. TCP already keeps state.

You can include supported settings in a URI or JDBC URL, such as `clickhouse://db.example/default?prefer_column_name_to_alias=true&max_block_size=8192`. HTTP and TCP check the same settings. Set `wait_for_async_insert=1` when enabling `async_insert` so the app can report server failures.

Enter settings as comma-separated pairs, for example `max_block_size=8192,join_algorithm='direct,hash',session_timezone=Asia/Kolkata`. The [settings parser](../backend/src/clickhouse/settings.rs) lists accepted names and values. HTTP keeps exact decimal tokens and nested object keys. TCP accepts INSERT SELECT and typed VALUES, including 256-bit integers, decimals, nested arrays, tuples and maps. For a zoned timestamp, use an explicit expression such as `toDateTime64('2025-02-03 12:00:00.123', 3, 'UTC')`. Ambiguous local times and excess fractional digits can prevent a write. For fractional timestamps before 1970, the grid writes signed Unix ticks. Raw HTTP statements use the server's parser, which can misread negative fractional seconds on ClickHouse 25.8. Use an explicit timestamp function with signed epoch ticks for these values. Use HTTP for other expressions or input formats. TCP decodes common aggregate states as JSON objects. Timing distributions include samples or bucket counts. The overflow count covers durations of 30 seconds or longer. The decoder also reads histogram points, weighted and BFloat16 quantiles and eligible Array and ForEach combinations. These include exact and sampled quantiles, t-digest centroids, distinct hashes, grouped arrays and the paired argument and value in `argMin` and `argMax`. For `uniqHLL12`, `uniqCombined` and `uniqCombined64`, the representation changes with cardinality. Small states can contain keys or hashes. Dense states contain a precision and an array of register values. TCP also decodes common nullable and conditional aggregates, variance, standard deviation, skewness, kurtosis, covariance, correlation, linear regression, weighted averages and bitwise states. Some combinations with tuple or collection results still need a cast or finalization. Hashes cannot recover the original strings. Unsupported sketch types still require server-side conversion. For example, an average retains its sum and count. To get the final result instead, use `finalizeAggregation(column)`. TCP also decodes native JSON, Dynamic and Variant values, including nested arrays, maps, tuples, enums and timestamps in shared storage. If the server uses a nested type that the decoder cannot read, try `output_format_native_write_json_as_string=1` or HTTP. **Server tools** opens inspectable queries in separate tabs. A missing system table or insufficient permission can prevent an individual view from loading.

## Redis

For a Cluster or Sentinel deployment behind address translation, enter an **Address map** such as `10.0.0.2:6379=127.0.0.1:36379@node-a.example,10.0.0.3:6379=127.0.0.1:36380@node-b.example`. Each entry gives the advertised endpoint, the reachable endpoint and an optional certificate name. Bracket IPv6 addresses. List all discovered primaries, including failover candidates. Use up to 64 mappings in 8192 bytes. Connection strings accept `redisPeers`, `addressMap` or `natMap`. A configured map rejects unlisted destinations. Enter the seed or Sentinel address as you reach it directly. Certificate names require verified TLS.

Set **Client name** to identify data sockets in `CLIENT LIST`. The name is optional and requires permission to run `CLIENT SETNAME`. Use up to 128 printable ASCII characters without spaces. The app sets the name on replacement data connections, including after failover. Sentinel monitor connections keep their separate credentials.

**Connect timeout** covers the route, discovery and login. **Command timeout** limits console commands, browsing and edits. The defaults are 10 and 15 seconds respectively. Explicit values use milliseconds, from 100 to 120,000 for connecting and 100 to 3,600,000 for commands. On timeout, check the outcome before retrying a write.

For example, `rediss://cache.example/0?client_name=studio&connectTimeoutMs=12000&commandTimeoutMs=20000`. The importer also accepts whole seconds for `socket_connect_timeout` and `socket_timeout`. Specify a timeout only once.

For standalone access, enter the host, port, optional ACL user, password and database number. For a local socket, enter its absolute path in Host or import `redis+unix:///tmp/redis%20test.sock?db=2&protocol=3`. Sockets cannot use TLS, SSH, Sentinel or Cluster.

For Sentinel, enter the Sentinel endpoints in Host, set Port to the Sentinel port, enter the service name and use the separate Sentinel credentials. The database credentials belong to the primary. The primary must allow `ROLE`. When the primary changes, the client refreshes its connections and withholds the pending command. Check the outcome before sending it again.

For Cluster, enable **Cluster**, use DB 0 and provide one or more seed hosts separated by commas. Every advertised primary must be reachable. Key scans span primaries. A topology change can invalidate a scan and require a restart. Server commands run on one node. Transactions and multi-key writes must stay in one hash slot. Use a shared hash tag such as `{order:42}` for related keys. Cross-slot `MGET` and `EXISTS` require confirmation and can see different points in time. The limit is 64 slots. `MGET` also needs `STRLEN` permission. The client can follow one verified redirect for supported commands. It never retries a write after an ambiguous network failure.

Open a key from the browser to inspect it. Each tab keeps its database and exact key bytes when you run `SELECT` elsewhere. An empty name appears as `""`. The byte `\xff` and the literal text `\\xff` open different keys.

Use **Next page** and **Previous page** to browse strings, hashes, lists, sets, sorted sets and streams. Pages show up to 200 items or 64 KiB of a string. The tab remembers the last 128 page positions. Each page reads the current data, so a change to a collection can move or repeat items. **Refresh** starts again at the first page. You can scroll sideways within a field or value. Partial strings and oversized items stay read-only.

Choose **Edit** beside a string, hash field, list item, set member or sorted-set score. Enter binary values as pairs of hex digits after `0x`. Choose **Review value** to check the command before applying. The inspector needs the complete value of the item and a writable connection. The command, including the original value and the guard script, must fit in 64 KiB.

Grant permission to read and update the key. When Redis denies `EVAL`, the app can edit strings, hash fields, list items and sorted-set scores using [WATCH and transactions](https://redis.io/docs/latest/develop/using-commands/transactions/). This requires `WATCH`, `UNWATCH`, `MULTI`, `EXEC`, `DISCARD` and access to the relevant read and write commands. Hash fields also need `HPTTL` or, before Redis 7.4, access to `INFO server`. Replacing a set member requires Redis 7 or later with scripting.

Redis checks the original value before writing and keeps the key’s current expiry. It refuses a changed list length or a duplicate set member. If a hash field has its own expiry, Redis 8 and later use [HSETEX](https://redis.io/docs/latest/commands/hsetex/) to keep it. Earlier versions refuse that change. A replacement with identical observed data can be indistinguishable from the original. If a connection drops during a write, check the key before retrying.

For an existing stream, choose **Append entry** and enter ordered JSON string pairs such as `[["kind","paid"],["tag","one"],["tag","two"]]`. Review the generated `XADD` command. Redis assigns the entry ID and keeps the current expiry. The editor never trims the stream or recreates a missing key. If Redis denies `EVAL_RO`, the app can use `XINFO STREAM`, `PEXPIRETIME` and a watched transaction instead. Refresh and review again if another writer changes the stream.

The key inspector shows up to 200 recent time-series samples, newest first. For Bloom and Cuckoo filters you can add a new item. For count-min sketches you can increment a count by 1 to 1,000,000. Top-K accepts new and ranked items with positive increments up to 100,000. The review warns when a new item could displace a ranked member. The server determines the affected member at write time. The sketch depth can lower this limit. A t-digest accepts a finite observation. Review the command before applying. The server rechecks the observed item, module settings, counters and expiry. A replacement key with identical observed state can be indistinguishable. These edits never create a missing key.

For a time series, choose an existing timestamp and review its new value. The edit requires Redis 7 or later with scripting, time-series and expiry permissions. The server checks that the value still matches and preserves the expiry. The editor leaves compaction series and affected filtered samples read-only. Choose **Add sample** to append or fill a missing timestamp. The point must fit the retention window without expiring an existing sample. The server rejects a duplicate timestamp or a change that the series would ignore. Use the console for deletions.

Open a RedisJSON key to inspect up to 256 KiB. Review a replacement of up to 64 KiB before applying. If the key changed, reload and review the new document. Expiring documents require Redis 7 or later. The editor checks the original document and preserves its absolute expiry. The server must permit the JSON, expiry and transaction commands it uses.

### Redis Search

In **Console**, choose **Indexes**, then **Inspect index**. Use **Search documents** to start a query. For example, `FT.SEARCH products @title:$term NOCONTENT SORTBY score ASC LIMIT 0 25 PARAMS 2 term red DIALECT 2` requests up to 25 IDs. Select an ID to inspect its key. Use **Next page** to advance without retyping the query. Choose a stable sort order when paging. Concurrent writes can change page boundaries.

The console accepts up to 200 IDs per page. Use dialect 2 or later for parameters. The server must permit the requested Search commands. Index listing and metadata can arrive in full before display limits apply.

To summarize indexed data, run `FT.AGGREGATE products @title:$term TIMEOUT 2000 GROUPBY 0 REDUCE COUNT 0 AS n REDUCE SUM 1 @score AS points LIMIT 0 1 PARAMS 2 term red DIALECT 2`. This example returns a count and a total for matching documents. Use at most four grouping fields and eight named scalar reductions. The console requires a timeout of 1 to 5000 ms and a page size of 1 to 64. It displays the groups and omits the undefined leading [RESP2 count](https://redis.io/docs/latest/commands/ft.aggregate/).

For autocomplete, use `FT.SUGLEN names` and `FT.SUGGET names re WITHSCORES MAX 5`. Request 1 to 10 suggestions. For a JSON document's memory use, run `JSON.DEBUG MEMORY profile`.

## Microsoft SQL Server

**Login timeout** covers connection setup, including the SSH route or Java helper when used. **Query timeout** includes waiting for the session and running a request. Enter milliseconds, from 100 to 120,000 for login and 100 to 3,600,000 for queries. A request that expires in the queue never starts. An in-flight timeout closes the session. Verify the outcome of writes before retrying.

The importer accepts explicit `connectTimeoutMs` and `queryTimeoutMs` values. Standard [JDBC login and query times](https://learn.microsoft.com/en-us/sql/connect/jdbc/setting-the-connection-properties) use seconds, as in `jdbc:sqlserver://db.example:1433;encrypt=true;loginTimeout=20;queryTimeout=90;packetSize=4096;workstationID=studio`. ADO.NET accepts `Connect Timeout`, `Command Timeout`, `Packet Size` and `Workstation ID`.

**Workstation ID** is a client-supplied label of up to 128 UTF-16 units. **Packet size** requests a [network packet size](https://learn.microsoft.com/en-us/sql/database-engine/configure-windows/configure-the-network-packet-size-server-configuration-option) between 512 and 16,383 bytes for TLS or up to 32,767 bytes for plaintext. SQL Server may negotiate a different size.

Enter a host and TCP port, or enter `host\instance` and clear Port for discovery. SSH requires a fixed TCP port. Choose SQL credentials, a supplied Microsoft Entra token or the current macOS Kerberos ticket. Kerberos needs a fully qualified service name. Kerberos and Azure redirects both require verified TLS and a direct connection.

**Strict encryption (TDS 8.0)** starts verified TLS before the SQL Server handshake. It accepts `Encrypt=Strict` in an imported profile. Use a server that supports [TDS 8.0](https://learn.microsoft.com/en-us/sql/relational-databases/security/networking/tds-8-and-tls-1-3). A custom CA file can contain a PEM bundle or one DER root. Custom roots replace system trust. Strict mode refuses an unverified certificate or an older protocol.

**Azure CLI** uses the active local [Azure CLI account](https://learn.microsoft.com/en-us/cli/azure/account?view=azure-cli-latest#az-account-get-access-token) to obtain a token on each new connection. Use a direct public `*.database.windows.net` logical server on port 1433 with system trust and verified TLS. Leave the login and password empty. A pasted token must be replaced manually when it expires.

**Managed identity** requests a token from [Azure VM metadata](https://learn.microsoft.com/en-us/entra/identity/managed-identities-azure-resources/how-to-use-vm-token) on the machine running the app. Leave the client ID empty for the system identity or supply a user-assigned client UUID. This requires the same public Azure SQL endpoint and trust settings as Azure CLI. A laptop connected to an Azure VM over SSH cannot borrow its identity.

Set application name, language, date order, transaction isolation and lock timeout in milliseconds as needed. A lock timeout of zero fails immediately on contention. Select the full script to run multiple batches. A line containing `GO 2` repeats the preceding batch twice. The limit is 64 batches including repetitions.

### Always Encrypted

Use **Always Encrypted** to access encrypted columns with the [Microsoft JDBC driver](https://learn.microsoft.com/en-us/sql/connect/jdbc/using-always-encrypted-with-the-jdbc-driver). This option starts a separate Java process per session and needs a local JDK 17 or newer. The app includes the driver. Choose SQL login, a Microsoft Entra token, Azure CLI or Azure VM managed identity. Use verified TLS without redirection. SQL logins with a local keystore can use SSH with a fixed TCP port. The app verifies the remote service name even when it connects through a local forward. For a direct connection to a named instance, enter `host\instance` and clear Port. SQL Server Browser supplies the TCP port. The app connects to the responding IP and verifies the original service name or your TLS name override. Entra tokens go to JDBC through a private pipe. For Kerberos on macOS, select your current ticket, enter a fully qualified service DNS name and leave the username and password empty. The Java helper uses the system GSS framework with the verified name and resolved port for the service principal. Choose a local JKS or PKCS#12 keystore, its password and one trusted RSA key alias. The private key and store must use the same password. Replacing the keystore requires fresh credentials.

To use **Azure Key Vault** instead, clear the keystore fields, enter the tenant UUID and pin a specific key version using `https://<vault>.vault.azure.net/keys/<name>/<version>`. Leave **Vault VM identity** blank to use Azure CLI. On an Azure VM, enter `system` to use its system-assigned identity or enter a user-assigned identity’s client UUID. This is independent of the SQL login. The app checks the vault’s tenant challenge and refuses opaque grants or a mismatch in tenant, audience or identity. The key must permit signature verification and key unwrapping. The database cannot choose a different key URL. Rotation requires editing the connection. The vault token stays outside the Java helper and is separate from the database login.

For a VBS enclave, supply your trusted **Enclave attestation URL (HGS)** using `https://<host>/Attestation`. The JVM must trust that service. The app does not fall back to unattested operation. Azure Attestation is unavailable. These integrations have local protocol tests. Verify your vault and attestation service before relying on them.

For an encrypted filter or write, use one statement with positional `?` markers. For example, `SELECT id FROM customers WHERE customer_ref = ?` can filter a deterministically encrypted reference. Choose **Encrypted parameters** and enter a JSON array in marker order.

```json
[{"sqlType":"nvarchar","value":"sample"}]
```

Enter each value as a string. The input accepts up to 256 parameters and 1 MiB. Each parameter requires encryption. A plaintext destination fails the statement. Match the [JDBC parameter type and precision](https://learn.microsoft.com/en-us/sql/connect/jdbc/using-always-encrypted-with-the-jdbc-driver) to the column.

- `nvarchar`, ASCII `varchar`, `uniqueidentifier` and `varbinary` (hex with a `0x` prefix) also accept JSON null.
- Use `tinyint`, `smallint`, `int`, `bigint`, `bit`, `real`, `float`, `money` or `smallmoney` for numeric values. Money values accept up to four decimal places.
- For `decimal(p,s)` and `numeric(p,s)`, include the precision and scale with no spaces. For example, `{"sqlType":"decimal(12,2)","value":"1099.95"}`. The app rejects extra decimal places and values too large for the bundled driver's encrypted format. The absolute value after scaling to an integer must be less than 2^119.
- Use ISO dates and times, such as `2024-02-29`, `2025-03-09T02:30:00.1234567` or `2025-03-09T02:30:00.7654321+05:30`. Supported types include `date`, `datetime`, `smalldatetime`, `datetime2(s)`, `datetimeoffset(s)` and `time(s)`. Specify the column scale from 0 to 7 where shown. The encrypted time-only binding supports milliseconds. Use whole minutes for `smalldatetime`.

Parameter values are visible during review and clear after the run. Keep them out of SQL text and query history. Results and exports can include decrypted data. Use parameterized SQL to edit encrypted columns. The grid cannot edit them directly. Windows certificate stores and Azure Attestation are unavailable.

## Cassandra

Use **Connections per host** for a pool of 1 to 16 connections. Connect and schema agreement timeouts accept 100 to 120,000 ms. The request timeout accepts 100 to 300,000 ms per request or page. Leave a setting blank to keep the driver or app default. Schema metadata accepts `none`, `basic` or `full`. Larger clusters can take longer to discover with full metadata.

**Routing** accepts `local` for a selected datacenter or an Astra bundle. Use `failover` with an explicit datacenter, a non-local consistency such as `QUORUM`, and `SERIAL` for conditional writes. Bundles do not support this override. Contact points must be trusted before discovery.

**Read policy** defaults to `none`. Choose `retry` to use the driver's retry policy for generated reads, or `speculative` to allow one additional coordinator request when a read is slow. This can increase cluster load. The app never applies either policy to user CQL or edits.

For example, `cassandras://db.example/orders?poolSize=2&requestTimeoutMs=10000&schemaMetadata=basic&readPolicy=retry`. Other import keys include `connectTimeoutMs`, `schemaAgreementMs` and `routing`.

List contact points as `cql-a.example,cql-b.example:9042`. Set the keyspace, local datacenter, optional rack, consistency and serial consistency. Page size ranges from 1 to 5000 rows. TCP keepalive uses seconds. Choose LZ4, Snappy or no compression.

Use **Contact points only** to restrict routing, or map private addresses to reachable endpoints. For example, `10.0.0.2=127.0.0.1:19042,10.0.0.3=127.0.0.1:29042` maps two peers. Include the seed's advertised IP if it differs from its reachable address. For verified TLS, assign a certificate name to each translated address or use a shared name. For example, `10.0.0.2=127.0.0.1:19042@a.example,10.0.0.3=127.0.0.1:29042@b.example` uses two names behind one gateway. Each explicit name overrides the shared name for that IP and port, including when used as a seed. Names require verified TLS. Verified TLS sends DNS SNI for named contact points and the configured cluster name. Discovered IP addresses without an override need a matching IP certificate. For SSH, use one contact point, turn on **Contact points only** and clear peer mappings.

For [Astra](https://docs.datastax.com/en/astra-db-serverless/databases/secure-connect-bundle.html), choose **Use secure connect bundle**. Select the original ZIP (up to 1 MiB). Use `token` as the username for an application token. The bundle provides the client identity and trust root. Discovery supplies the datacenter, proxy and node IDs. The app checks the file digest before using a saved token, so replacing the bundle requires saving again with fresh credentials. Use direct access without SSH, peer mappings or separate certificate files. Reconnect to refresh the proxy addresses.

For lists, sets, vectors and tuples, enter a JSON array. For maps and user-defined types, enter a JSON object. Include every field of a user-defined type. Nested frozen collections are supported. Quote high-precision numbers to preserve every digit. The editor also accepts the displayed CQL form. It checks the original collection before replacing the whole value. This can reset individual element TTLs. Frozen tuples, user-defined types and collections can identify rows when their complete values are available. For complex map keys, enter an array of key/value pairs. Duplicate keys and lossy values are refused.

## Creating a table

Select a PostgreSQL, MySQL, SQLite, ClickHouse, SQL Server or Cassandra connection. Choose **Tools → Create table** or search for **Create table** in Open Anything.

1. Check the destination and enter a table name. The grid starts with an editable `id` column.
2. Choose **+ Column** to add a row. Tab and Shift-Tab move between fields. Click the key, nullability or default cell to cycle through the choices. For a text default, enter the text without SQL quotes. **Text** with a blank value means an empty string. **None** omits the default.
3. Use **↑** to move a column up. Column order determines the order of a composite key. Cassandra uses partition and clustering keys. ClickHouse creates a MergeTree table and supports partition and sorting columns.
4. Choose **Open SQL** to put the statement in a new query tab. Check the types, constraints and destination before running it. The designer never executes SQL. Use the query editor for additional engine-specific clauses.

## Server tools

In a MySQL, SQLite, ClickHouse, Cassandra or SQL Server query tab, choose **Server tools**. Each command opens an inspectable query in another tab and follows the connection policy. Available results depend on server version, enabled features and catalog permissions.

## Reviewing changes

On MySQL, SQLite, SQL Server and ClickHouse data pages, click a column heading to sort ascending, descending or back to the default order. Sorting returns to the first page. For Cassandra, use CQL to order rows within a partition.

PostgreSQL has its own staged table editor. In a writable MySQL, SQLite, SQL Server, Cassandra or eligible ClickHouse table, double-click a cell or check rows and choose **Update** or **Delete**. For a multi-row update, enter a header and one row of replacements. Use **Review SQL** to check the statements and affected rows before applying them.

**Add rows** accepts pasted CSV or TSV. Files can also contain JSON arrays, JSON Lines, dbunk XML, Parquet or one Excel worksheet. The app uses the filename extension to detect these formats. To stage part of a file, enter a range such as `1001-1500` in **File rows** before choosing **Load to edit** or **Review file**. Records start at 1 after the header. A quoted value with a line break stays in one record. Leave the field blank to request every row. Each selection scans the file for parsing errors and checks its width. Only the selected values go to the editor. Review the complete selection before the first write. Use another range for larger files. Each confirmed selection is independent.

Include column names and omit generated columns. An unquoted `\N` means NULL. Quote it for literal text. An editable grid review accepts up to 10,000 inserts or 1,000 edits, 100,000 cells and 1 MiB of input. The generated insert review can reach 8 MiB. MySQL and ClickHouse split inserts into statements of up to 500 rows. Individual values, generated statements and specific engines can have tighter limits.

For larger inputs use **Review file**. The app checks the whole file, including any gzip trailer, and prepares each batch with the active driver. Inspect the SQL with **Previous** and **Next**. **Import** applies every reviewed batch, including those on other pages. The app stores the snapshot in an encrypted temporary file. Editing the original after review cannot change the writes.

The file path supports up to 50 million rows and 8 GiB before and after decompression. The temporary review is limited to 16 GiB and 100,000 batches. The driver checks the destination and regenerates the SQL from the encrypted snapshot. A mismatch stops the import. The progress count shows rows processed so far. Wait for the commit result before treating them as saved. **Stop import** requests cancellation. If the server has already received a commit, wait for the result. Check the table before retrying an interrupted write.

- SQLite and MySQL use one transaction for the whole file or pinned selection. A conflict on the last page rolls back the earlier pages too. Finish any open transaction first. MySQL requires InnoDB. Allow space for the transaction log and expect longer locks on large files.
- SQL Server uses one transaction for a multi-row review, including all pages of a file or pin. A conflict rolls back the entire review. Finish any open transaction and disable implicit transactions first. If the server does not acknowledge a commit, check the stored rows before retrying.
- Cassandra can apply up to 128 changes in one [conditional batch](https://cassandra.apache.org/doc/latest/cassandra/developing/cql/dml.html#batch). The rows must have the same partition key and the statements must fit in 32 KiB. A conflict rejects the whole batch. Larger reviews and mixed partitions use individual conditional writes. Each file page is checked separately. Earlier confirmed writes stay committed if a later write fails. Reload after a conflict. The editor refuses updates that could recreate a missing row.
- ClickHouse editing requires an eligible local MergeTree table with a stable UUID. Review and apply check for a single match. A concurrent writer can still change the match before a mutation runs. ClickHouse cannot roll these changes back. Confirmed insert batches stay committed if the next one fails.

In SQL Server or Cassandra **Structure**, choose a column or index operation to open an editable statement in a query tab. SQL Server can also rename a table. Cassandra only permits renaming primary key columns. Review the draft and run it explicitly.

## Comparing and moving rows

1. Open **Export** on a selection or retained grid and choose **Pin these rows**. A new pin replaces the previous one. Clear it when finished. Pins stay in memory for the current app session.
2. Open **Export** on another result and choose **Compare**. Leave the keys blank to compare column names and positions, plus data types when both grids supply them. To compare rows, both results need the same named columns. Use a unique, non-null key such as `tenant_id,id` or a JSON array such as `["tenant,id","row id"]`. The report lists added, missing and changed rows. Values compare as exact text and NULL, without database collation or numeric coercion.
3. For a file, choose **Insert script**, set the destination engine, schema or keyspace and table, and preview the script. Check types and keys before running it. Cassandra INSERT can overwrite an existing key.
4. For a writable destination with **Add rows**, choose **Use pinned rows**, check the headers and values, and review the generated changes.

The steps above use captured rows only. A page or a selection can cover part of a table. Partial results with omitted data cannot be compared or transferred. A capture is limited to 8 MiB and 100,000 cells including headings. Comparison and INSERT scripts accept up to 10,000 rows. The preview shows the first 64 KiB of a report or script. Saved output is limited to 8 MiB.

### Compare or copy whole tables

1. On the source table, choose **Export**, **Compare**, then **Pin whole table**. This reads all rows once, regardless of the grid selection or page. The app keeps one encrypted temporary snapshot. A new pin replaces it.
2. For a comparison, open **Export** and **Compare** on the destination. Enter unique, non-null key columns and choose **Compare whole tables**. Choose a new JSON report. Column order can differ. The two snapshots reflect their separate read times. Allow temporary space for sorting. Comparison runs use anonymous scratch files.
3. Choose **Rows** to select source-only keys, current-only keys, unchanged rows, changed values from either side, or new and changed source rows together. **Pin rows** reads the current table and replaces the encrypted pin with the selection. If nothing matches, the pin stays unchanged. When both pins come from SQLite, the comparison includes each value’s storage class. The JSON report includes `beforeStorage` and `afterStorage` for the corresponding rows. For example, integer 1 and text "1" are distinct keys. Comparisons across engines use driver text. Two strings can differ here and still match under a database collation. **Save pinned CSV** writes the snapshot without contacting either server.
4. For a copy, choose **Add rows** on the destination and review the pinned table. Use **File rows** to select a range. On PostgreSQL, choose **Import CSV** and **Inspect pinned table**, then map the columns and review the transfer. The PostgreSQL conversion limit is 512 MiB. This copies rows as inserts.
5. To update existing rows, pin **Changed · source values** and check the rows to update on the destination. To copy changes in the other direction, pin **Changed · current values** and select rows on the source. Open **Update** and choose **Review pinned changes** with the replacement field empty. On PostgreSQL, start with an empty draft, right-click a checked row and choose **Stage pinned changes**. Right-clicking an unchecked row stages just that row. Check the proposed edits before applying them.

The selected rows must still match every original value from the comparison, including NULLs. The app refuses a missing, duplicate or stale match. It uses the table's normal write checks and never deletes rows during this operation. Select up to 128 rows for PostgreSQL or 1,000 in the shared grid. A selection can include up to 100,000 cells and 1 MiB of replacements. Individual engine limits still apply. For Cassandra, check the review for a single conditional batch. Individual statements can commit separately. ClickHouse checks for competing mutations before sending one update, but other writers can still race it.
5. Choose **Clear table pin** to release the snapshot. Quitting the app also releases it. Temporary import reviews have their own lifetimes.

### Saving query results

Saved CSV and TSV files include column names. The default NULL marker is an unquoted `\N`. Quoted text preserves literal `\N`, empty strings, tabs and line breaks. Copying cells to the clipboard keeps the spreadsheet paste format.

In a saved XLSX result, the default marker leaves SQL NULL cells blank. Empty text remains a string. If you choose a custom marker that also appears as text, the export stops so you can choose a different marker.

### Whole tables and large files

Open a table and choose **Export** and **Whole table**. SQLite, MySQL, SQL Server, Cassandra and ClickHouse read every column and row again on the current session. Grid selection, page and sort do not apply. Whole-table MySQL and MariaDB exports include invisible columns, including invisible primary keys. On PostgreSQL, select CSV stream, TSV, JSON stream, JSON Lines, XML, XLSX stream or Parquet and choose **Stream whole table**. The read uses a fresh committed snapshot with a five-minute deadline. **Save captured table** writes the existing bounded snapshot. CSV still opens the transfer tool.

For PostgreSQL import, choose the JSON, JSON Lines, XML or Parquet file in the CSV transfer tool. The app converts the source into a private copy using the selected CSV settings before review. Review the column mapping and confirm the import. The copy has a 512 MiB limit. Changes to the original after inspection do not affect the reviewed rows.

For a split export, cycle **Compression** to ZIP with 10,000, 100,000 or 1,000,000 rows per file. The exporter writes a single archive with numbered parts and `table.json`. Each part opens independently. Use the ZIP directly for review, comparison or conversion. Keep the part names, order and headers intact. The archive can contain up to 10,000 parts. File import limits still apply to the whole archive.

The shared exporter supports UTF-8 CSV, TSV, JSON arrays, JSON Lines and XML with optional gzip. Parquet uses Snappy. XLSX uses internal ZIP compression. A JSON array contains one object per row. An empty JSON array has no headers, so use a split ZIP to preserve the schema of an empty table.

XLSX stream writes one worksheet per file with a header and up to 1,048,575 data rows. Choose a split ZIP for larger tables. Text stays text, including formulas and large numbers. Each cell must fit 32,767 UTF-16 units. Unmodified dbunk streaming workbooks distinguish blank cells (NULL), empty strings and literal `\N`. Editing and resaving in another tool can remove this distinction.

CSV and TSV include headers and use an unquoted `\N` for NULL. JSON Lines contains strings or null. A decoded row must fit 16 MiB, including cell overhead. Driver and server limits can stop the read earlier. Cancellation may close a busy session. Choose a new file each time.

- For a comparison, open **Compare**, enter a unique non-null key and choose **Compare files** or **Compare TSV files**. Select the original, then the new file, then a new JSON report. Both files need the same named columns. Column order may differ. Allow temporary disk space for sorting. The files can reflect different points in time.
- For an INSERT script, open a grid with matching headers in the same order. In **Insert script**, set the destination and choose **File to script** or **TSV to script**. The converter uses the grid's column types when available and preserves input order and duplicates. It does not run the script. Review types and keys before executing it.

The shared file reader accepts up to 8 GiB before and after decompression and 50 million rows. CSV and TSV accept 1,600 columns, 1 MiB per field and 8 MiB per record. The comparison sorter applies its own 8 MiB record budget.

- JSON files contain an array of flat objects. JSON Lines uses one object per line, with a `.jsonl` or `.ndjson` extension. Use the same unique names throughout. Property order can change. Nested objects and arrays require conversion first.
- dbunk XML starts with a `table` element and a `columns` header. Rows use `cell` for text, `null` for SQL NULL and `cell64` for base64-encoded text containing characters XML cannot represent. The reader rejects DTDs.
- For XLSX in the shared grid, save one visible sheet with a complete first row of column names. Paste formulas as values first. Numeric dates stay as serial numbers. In ordinary third-party workbooks a cell containing `\N` becomes NULL. Empty cells become empty text. Allow temporary disk space for a private workbook copy of up to 256 MiB and converted data of up to 512 MiB. PostgreSQL’s **Import XLSX** tool has its own sheet picker and header detection.
- Parquet exports use nullable UTF-8 columns. This preserves leading zeros, large numbers and formatted timestamps as shown by the driver. The reader also accepts flat integer, boolean and floating point columns. Remove outer gzip compression before opening Parquet.

An INSERT script can reach 8 GiB with up to 8 MiB per statement. A failed conversion or comparison leaves no partial output.

### Comparing table structures

In **Export**, choose **Structure**. Leave **Table names** blank to pin the current table, or enter up to 64 names from this namespace. Separate names with commas or enter a JSON array for names containing commas. Choose **Pin structure**.

Open the destination table and choose **Compare structure**. A single pin compares with the current table, even when the names differ. With several pinned tables, a blank destination list reads the same names from the current namespace. You can also supply a different list. A failed catalog read stops the comparison. Tables in only one list need manual review.

**Preview migration** suggests changes within one dialect. It can add eligible nullable columns, including PostgreSQL arrays, nested frozen Cassandra collections, tuples and vectors. Static Cassandra columns require matching partition and clustering keys. Supported constants include PostgreSQL JSON and empty arrays, SQLite real numbers, SQL Server binary literals and wide ClickHouse integers. The preview also recognizes eligible date, time and UUID defaults. Missing literal defaults can be set on eligible PostgreSQL, MySQL, SQL Server and ClickHouse columns.

For PostgreSQL and SQL Server, widening suggestions include larger integer types, timestamp or time precision and eligible variable-length columns. A decimal change must preserve capacity on both sides of the decimal point. Widening requires matching column positions and excludes keys, computed values and defaults.

The preview can suggest simple indexes on all six engines, Cassandra storage-attached indexes and collection targets, selected CHECK constraints, PostgreSQL and SQL Server UNIQUE constraints, and PostgreSQL or MySQL foreign keys to unchanged primary keys. Include both tables on both sides. Supported predicates include grouped AND and OR conditions, IN lists, BETWEEN, NULL checks, exact decimal comparisons and comparisons between compatible columns. Review cascades, expression indexes, function defaults and ambiguous expressions manually.

Check for name conflicts outside the selection, existing rows, dependencies and locking before running any change. The preview never runs SQL. Each table can hold 4 MiB of metadata, with up to 16 MiB on each side. The report and script together can use 8 MiB. Cross-engine comparisons focus on columns and available primary keys. Catalog reads may reflect different points in time.

[Coverage and limitations](adapter-coverage.html) · [Local driver checks](LOCAL_CHECKS.md#disposable-adapter-checks)
