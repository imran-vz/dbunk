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

## Disposable adapter checks

These checks create new databases. Use them only with explicit permission to run local fixtures. They require local Docker, Python 3.10 or newer and OpenSSL. The driver probe creates a temporary profile for each case. It never opens the app or accepts a saved database URL.

```bash
cargo build --manifest-path backend/Cargo.toml --features isolated-profile --example adapter_probe
python3 tools/native/adapter_fixtures.py
```

Pass fixture names to narrow the run, for example `postgres-tls redis-tls clickhouse-tls`. SQL Server Developer is opt-in. After accepting [Microsoft’s license terms](https://go.microsoft.com/fwlink/?linkid=857698), include `--accept-sql-server-eula` to enable it. Its Linux image uses amd64 and needs emulation on Apple Silicon.

Each fixture publishes random ports on IPv4 loopback and uses new container storage. The runner removes its containers and anonymous volumes on exit. Downloaded images stay in Docker's cache. After a forced termination, inspect `docker ps -a --filter label=dbunk.adapter-test` and confirm ownership before removing anything. The Redis Cluster fixtures check one and three primaries. The latter checks key placement on separate servers. Synthetic protocol tests cover redirects. The `sqlite` case runs SQLite and SQLCipher against new files and needs no Docker server. The `postgres` case includes a temporary Unix socket that forwards to the disposable server. It tests socket transport, not peer authentication. The `cassandra-auth` case creates a password-authenticated role inside its disposable cluster.

The grid probes execute reviewed inserts, updates and deletes. SQL Server and Cassandra also exercise a conflict after a confirmed write, generated INSERT scripts, column changes and index changes. The TLS probes include a mismatched certificate name. The Sentinel probe changes the advertised primary while the first server still accepts writes and checks that the interrupted write reaches neither server.
