# Connection settings

Choose an engine before entering credentials. Test opens a short-lived connection. Save records the settings and uses the profile's credential store. Changing a host, fallback list, identity, TLS policy or route can require the password again. Keep passwords and tokens out of free-form settings.

Use server-side permissions for read-only access. Review a write before applying it. If you stop a query or lose the connection during a write, check the server before retrying.

## PostgreSQL

Use **Import URI from clipboard** on a new connection, or enter a service name and choose **Import service file**. The file picker reads one named section from a local UTF-8 file up to 1 MiB. For example, a service called `reporting` can use these settings.

```ini
[reporting]
host=pg-a.example,pg-b.example
port=5432,5433
dbname=reports
user=reader
sslmode=verify-full
sslrootcert=/absolute/path/to/ca.pem
channel_binding=require
application_name=dbunk
connect_timeout=8
```

Service timeouts use seconds. The form uses milliseconds. Review the imported fields before connecting. The importer does not follow includes or consult password files. In the form, alternate hosts without a port inherit the primary port. Use brackets around an IPv6 address when specifying a port.

A fallback host is eligible only if the TCP connection fails. No login, transaction or query is replayed. Channel binding accepts `disable`, `prefer` and `require`. Required binding needs TLS and compatible authentication. Choose **Verify full** to check both trust and identity. Use one endpoint for SSH, backup and restore.

## MySQL and MariaDB

Choose TCP or an absolute Unix socket path. Enter alternate TCP hosts as `db-b.example:3307,db-c.example`. A socket and an SSH route cannot be combined. With **Verify identity**, use the DNS name on the certificate even if the TCP route is a local forward. **Preferred** permits plaintext when TLS is unavailable.

Use a matching UTF-8 character set and collation. Session settings include a time zone such as `+05:30`, a comma-separated SQL mode such as `STRICT_ALL_TABLES,NO_ENGINE_SUBSTITUTION`, transaction isolation and the InnoDB lock wait in seconds. Some SQL modes restrict visual schema editing. Seed jobs apply their own strict session settings.

## SQLite

Choose an existing absolute path, or turn on **Create new file on save** and type a new path. Creation refuses to overwrite an existing file. If saving the profile fails after file creation, turn off creation before retrying. Enter `:memory:` for a writable temporary database that disappears when the session closes.

For SQLCipher, enter a passphrase and choose compatibility version 1 through 4 if the file needs it. An incorrect passphrase fails the open. Turning off SQLCipher does not decrypt a file.

**Attachments** accepts a JSON array of up to ten existing files. Each schema needs a unique name other than `main` or `temp`.

```json
[{"schema":"archive","path":"/absolute/path/archive.sqlite"}]
```

An encrypted session uses the same passphrase for each attachment. Read-only sessions open attachments read-only. TLS does not apply to these local files.

## ClickHouse

Choose HTTP, HTTPS, native TCP or native TCP with TLS. Use a proxy path only for HTTP or HTTPS. Turn on **Keep HTTP session** for temporary tables and session state. TCP already keeps state.

Enter settings as comma-separated pairs, for example `max_block_size=8192,join_use_nulls=1,session_timezone=Asia/Kolkata`. The [settings parser](../backend/src/clickhouse/settings.rs) lists accepted names and values. Use HTTP for inserts with unsupported literal expressions or input formats. **Server tools** opens inspectable queries in separate tabs. A missing system table or insufficient permission can prevent an individual view from loading.

## Redis

For standalone access, enter the host, port, ACL user if required, password and database number. For Sentinel, enter the Sentinel endpoints in Host, set Port to the Sentinel port, enter the service name and use the separate Sentinel credentials. The database credentials belong to the primary. The primary must allow `ROLE`. Reconnect after a Sentinel failover.

For Cluster, enable **Cluster**, use DB 0 and provide one or more seed hosts separated by commas. Every advertised primary must be reachable. Key scans span primaries. A topology change can invalidate a scan and require a restart. Server commands run on one node. The client can follow one verified redirect for supported commands. It never retries a write after an ambiguous network failure.

## Microsoft SQL Server

Enter a host and TCP port, or enter `host\instance` and clear Port for discovery. SSH requires a fixed TCP port. Choose SQL credentials, a supplied Microsoft Entra token or the current macOS Kerberos ticket. Kerberos needs a fully qualified service name. Kerberos and Azure redirects both require verified TLS and a direct connection.

Set application name, language, date order, transaction isolation and lock timeout in milliseconds as needed. A lock timeout of zero fails immediately on contention. Select the full script to run multiple batches. A line containing `GO 2` repeats the preceding batch twice. The limit is 64 batches including repetitions.

## Cassandra

List contact points as `cql-a.example,cql-b.example:9042`. Set the keyspace, local datacenter, optional rack, consistency and serial consistency. Page size ranges from 1 to 5000 rows. TCP keepalive uses seconds. Choose LZ4, Snappy or no compression.

Use **Contact points only** to restrict routing, or map private addresses to reachable endpoints. For example, `10.0.0.2=127.0.0.1:19042,10.0.0.3=127.0.0.1:29042` maps two peers. Include the seed's advertised IP if it differs from its reachable address. Verified TLS requires a shared certificate name when the IP changes. The current driver does not send DNS SNI.

## Editing SQL Server and Cassandra tables

Double-click a supported cell in a base table, enter a value or choose NULL, then select **Review SQL**. Check the generated statement before applying it. The update uses the primary key and original cell value. A stale page, changed value or incomplete key requires a refresh. Cassandra refuses an edit from a missing value because a conditional update could recreate a deleted row. Use the query editor for key changes, multiple rows or unsupported types.

[Coverage and limitations](adapter-coverage.html) · [Local driver checks](LOCAL_CHECKS.md#disposable-adapter-checks)
