"""Check native adapters against new, short-lived loopback containers only.

Build backend's adapter_probe example with isolated-profile first, or use
--relational-helpers to build and run the dedicated helper tests.
SQL Server requires --accept-sql-server-eula. No existing server or volume is reused.
"""

import argparse
import asyncio
import contextlib
import hashlib
import json
import os
import re
import secrets
import socket
import subprocess
import tempfile
import time
import uuid
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

from ae_fixture import prepare
from bundle_fixture import check_bundle

ROOT = Path(__file__).resolve().parents[2]
CASES = {
    "sqlite": (None, [], ["sqlite", "sqlcipher"]),
    "postgres": (
        "postgres:18-alpine",
        [5432],
        ["postgres", "postgres-alternate", "postgres-unix", "postgres-allow"],
    ),
    "postgres-debug": ("postgres:18-bookworm", [5432], ["postgres-debug"]),
    "postgres-tls": (
        "postgres:18-alpine",
        [5432],
        ["postgres-tls", "postgres-allow-tls", "postgres-direct"],
    ),
    "mysql-tls": ("mysql:8.4", [3306], ["mysql-verified"]),
    "mysql": (
        "mysql:8.4",
        [3306],
        [
            "mysql",
            "mysql-tls",
            "mysql-failover",
            "mysql-socket",
            "mysql-route",
            "mysql-legacy",
            "mysql-sjis",
        ],
    ),
    "mariadb": ("mariadb:11.4", [3306], ["mariadb", "mariadb-legacy", "mariadb-sjis"]),
    "clickhouse": (
        "clickhouse/clickhouse-server:25.8",
        [8123, 9000],
        ["clickhouse", "clickhouse-tcp", "clickhouse-tcp-timeout"],
    ),
    "clickhouse-tls": (
        "clickhouse/clickhouse-server:25.8",
        [8443, 9440],
        ["clickhouse-tls", "clickhouse-tcp-tls"],
    ),
    "cassandra-tls": ("cassandra:5.0", [9042], ["cassandra-tls"]),
    "sentinel": ("redis:7-alpine", [26379], ["sentinel"]),
    "redis": ("redis:7-alpine", [6379], ["redis", "redis-unix", "redis-watch"]),
    "redis8": ("redis:8-alpine", [6379], ["redis8", "redis8-watch"]),
    "redis-json": ("redis/redis-stack-server:7.4.0-v8", [6379], ["redis-json"]),
    "redis-tls": ("redis:7-alpine", [6379], ["redis-tls"]),
    "redis-multi": ("redis:7-alpine", [], ["redis-cluster"]),
    "redis-cluster": ("redis:7-alpine", [6379], ["redis-cluster"]),
    "cassandra-auth": ("cassandra:5.0", [9042], ["cassandra-auth", "cassandra-bundle"]),
    "cassandra": ("cassandra:5.0", [9042], ["cassandra"]),
    "sqlserver-tls": (
        "mcr.microsoft.com/mssql/server:2022-latest",
        [1433],
        ["sqlserver-verified", "sqlserver-ae"],
    ),
    "sqlserver-strict-tls": (
        "mcr.microsoft.com/mssql/server:2025-latest",
        [1433],
        ["sqlserver-strict"],
    ),
    "sqlserver": (
        "mcr.microsoft.com/mssql/server:2022-latest",
        [1433],
        ["sqlserver", "sqlserver-tls", "sqlserver-timeout"],
    ),
}
# A separate fresh server for each policy keeps the ordinary TLS checks and
# proves the missing-certificate rejection against the same login.
for engine in ("postgres", "mysql", "clickhouse", "cassandra"):
    CASES[engine + "-mtls"] = CASES[engine + "-tls"]


def docker(*args, env=None, check=True, timeout=120):
    result = subprocess.run(
        ["docker", *args],
        check=False,
        text=True,
        capture_output=True,
        env=env,
        timeout=timeout,
    )
    if check and result.returncode:
        raise RuntimeError(result.stderr[-1000:])
    return result.stdout.strip()


def cert(directory):
    """Make a unique local trust anchor with separate server and client identities."""

    def openssl(*args):
        subprocess.run(
            ["openssl", *args], cwd=directory, check=True, capture_output=True
        )

    openssl(
        "req",
        "-x509",
        "-newkey",
        "rsa:2048",
        "-nodes",
        "-keyout",
        "ca.key",
        "-out",
        "ca.crt",
        "-days",
        "1",
        "-subj",
        "/CN=dbunk fixture",
        "-addext",
        "basicConstraints=critical,CA:TRUE",
        "-addext",
        "keyUsage=critical,keyCertSign,cRLSign",
    )
    for label, cn, usage in [
        ("tls", "localhost", "serverAuth"),
        ("client", "dbunk", "clientAuth"),
    ]:
        openssl(
            "req",
            "-new",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-keyout",
            label + ".key",
            "-out",
            label + ".csr",
            "-subj",
            "/CN=" + cn,
        )
        ext = "basicConstraints=critical,CA:FALSE\nextendedKeyUsage=" + usage + "\n"
        if label == "tls":
            ext += "subjectAltName=DNS:localhost\n"
        (Path(directory) / "ext").write_text(ext)
        openssl(
            "x509",
            "-req",
            "-in",
            label + ".csr",
            "-out",
            label + ".crt",
            "-days",
            "1",
            "-CA",
            "ca.crt",
            "-CAkey",
            "ca.key",
            "-CAcreateserial",
            "-extfile",
            "ext",
        )


def relational_tests():
    # Build before the temporary credentials exist. Only the test process
    # receives them, and it can only connect to a random loopback port.
    build = subprocess.run(
        [
            "cargo",
            "test",
            "--manifest-path",
            str(ROOT / "backend/Cargo.toml"),
            "--lib",
            "--features",
            "isolated-profile",
            "--no-run",
            "--message-format=json-render-diagnostics",
        ],
        check=True,
        stdout=subprocess.PIPE,
        text=True,
    )
    for line in build.stdout.splitlines():
        artifact = json.loads(line)
        if (
            artifact.get("executable")
            and artifact["target"]["name"] == "dbunk_lib"
            and artifact["profile"]["test"]
        ):
            return Path(artifact["executable"])
    raise RuntimeError("Relational helper tests were not built")


def run_helpers(binary, kind, port, env, secret):
    if kind.startswith("postgres"):
        test = "postgres::object_service::helper_tests::disposable_postgres_helpers"
    elif kind.startswith("clickhouse"):
        test = "dispatch::copy::tests::disposable_clickhouse_copy"
    else:
        test = "dispatch::copy::tests::disposable_mysql_helpers"
    result = subprocess.run(
        [binary, "--ignored", "--exact", test],
        env={
            **{k: v for k, v in os.environ.items() if not k.startswith("DBUNK_")},
            **env,
            "DBUNK_HELPER_PORT": str(port),
        },
        text=True,
        capture_output=True,
        timeout=90,
    )
    if result.returncode or "1 passed" not in result.stdout:
        diagnostic = (result.stdout + result.stderr).replace(secret, "[redacted]")
        raise RuntimeError(diagnostic[-1800:])
    mode = "TLS" if "DBUNK_CA" in env else "plaintext"
    if "DBUNK_CLIENT_CERT" in env:
        mode += " with client certificate"
    print(f"{kind} helpers ({mode}) PASS", flush=True)


def run_probe(binary, probe, port, env, secret):
    # The alternate-host check needs a refused connection. Reserve
    # an unused loopback port without ever listening on it.
    with socket.socket() as refused:
        refused.bind(("127.0.0.1", 0))
        env["DBUNK_REFUSED_PORT"] = str(refused.getsockname()[1])
        result = subprocess.run(
            [binary, probe, port],
            check=False,
            env={
                **{k: v for k, v in os.environ.items() if not k.startswith("DBUNK_")},
                **env,
            },
            capture_output=True,
            text=True,
            timeout=90,
        )
    print(
        probe + (" (client certificate)" if "DBUNK_CLIENT_CERT" in env else ""),
        "PASS"
        if not result.returncode
        else "FAIL " + result.stderr[-1200:].replace(secret, "[redacted]"),
        flush=True,
    )
    if result.returncode:
        failures.append(probe)
    return result


def mysql_route(binary, primary, env, secret):
    # A second independent server is sufficient to verify read_only selection.
    # No replication configuration or persistent volume is required.
    name = "dbunk-test-" + uuid.uuid4().hex
    variables = {
        "MYSQL_DATABASE": "dbunk",
        "MYSQL_USER": "dbunk",
        "MYSQL_PASSWORD": secret,
        "MYSQL_ROOT_PASSWORD": secrets.token_hex(18),
    }
    flags = [part for key in variables for part in ("-e", key)]
    replica = docker(
        "create",
        "--name",
        name,
        "--label",
        "dbunk.adapter-test=" + name,
        "-p",
        "127.0.0.1::3306",
        *flags,
        CASES["mysql"][0],
        env={**os.environ, **variables},
    )
    try:
        docker("start", replica)
        port = docker("port", replica, "3306/tcp").removeprefix("127.0.0.1:")
        for _ in range(90):
            ready = docker(
                "exec",
                replica,
                "sh",
                "-ec",
                'export MYSQL_PWD="$MYSQL_ROOT_PASSWORD"; exec mysql -h 127.0.0.1 -uroot -Nse "SET GLOBAL read_only=ON; SELECT @@global.read_only"',
                check=False,
                timeout=10,
            )
            if ready == "1":
                break
            time.sleep(1)
        else:
            raise RuntimeError("MySQL read-only peer failed to start")
        run_probe(
            binary, "mysql-route", primary, {**env, "DBUNK_REPLICA_PORT": port}, secret
        )
    finally:
        docker("rm", "-f", "-v", replica)


def run(kind, binary):
    with contextlib.ExitStack() as sockets:
        run_isolated(kind, binary, sockets)


def run_isolated(kind, binary, sockets):
    def reserved_port():
        # Hold the advertised port so a missing translation cannot reach an
        # existing database. Only the Docker-assigned destination may answer.
        sock = sockets.enter_context(socket.socket())
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]

    image, ports, probes = CASES[kind]
    mutual = kind.endswith("-mtls")
    if mutual:
        kind = kind.removesuffix("-mtls") + "-tls"
    name = "dbunk-test-" + uuid.uuid4().hex
    secret = "Test.29a" + secrets.token_hex(16)
    env = {
        "DBUNK_ADAPTER_FIXTURE": "disposable-loopback",
        "DBUNK_FIXTURE_SECRET": secret,
    }
    if image is None:
        with tempfile.TemporaryDirectory() as tmp:
            library = Path(tmp) / "fixture.dylib"
            subprocess.run(
                [
                    "cc",
                    "-dynamiclib",
                    "-o",
                    library,
                    ROOT / "tools/native/sqlite_extension_fixture.c",
                ],
                check=True,
                timeout=30,
            )
            env["DBUNK_EXTENSION"] = str(library)
            env["DBUNK_EXTENSION_PIN"] = hashlib.sha256(
                library.read_bytes()
            ).hexdigest()
            for probe in probes:
                run_probe(binary, probe, "0", env, secret)
        return
    flags = ["--name", name, "--label", "dbunk.adapter-test=" + name]
    for port in ports:
        flags += ["-p", f"127.0.0.1::{port}"]
    variables = {}
    cmd = []
    tls = kind.endswith("-tls")
    if kind.startswith("postgres"):
        variables = {"POSTGRES_PASSWORD": secret, "POSTGRES_USER": "dbunk"}
        if kind == "postgres-debug":
            flags += ["--entrypoint", "sh"]
            cmd = [
                "-ec",
                "apt-get -qq update && apt-get install -qqy --no-install-recommends postgresql-18-pldebugger && exec docker-entrypoint.sh postgres -c shared_preload_libraries=plugin_debugger",
            ]
        if tls:
            flags += ["--entrypoint", "sh"]
            cmd = [
                "-ec",
                "chown postgres /tmp/tls.key; chmod 600 /tmp/tls.key; exec docker-entrypoint.sh postgres -c ssl=on -c ssl_min_protocol_version=TLSv1.3 -c ssl_cert_file=/tmp/tls.crt -c ssl_key_file=/tmp/tls.key -c ssl_ca_file=/tmp/ca.crt",
            ]
    elif kind in ("mysql", "mysql-tls", "mariadb"):
        variables = {
            "MYSQL_DATABASE": "dbunk",
            "MYSQL_USER": "dbunk",
            "MYSQL_PASSWORD": secret,
            "MYSQL_ROOT_PASSWORD": secrets.token_hex(18),
        }
        if tls:
            cmd = [
                "--ssl-ca=/tmp/ca.crt",
                "--ssl-cert=/tmp/tls.crt",
                "--ssl-key=/tmp/tls.key",
            ]
    elif kind.startswith("clickhouse"):
        variables = {"CLICKHOUSE_USER": "dbunk", "CLICKHOUSE_PASSWORD": secret}
        if args.relational_helpers:
            variables["CLICKHOUSE_DEFAULT_ACCESS_MANAGEMENT"] = "1"
        cmd = ["--", "--max_server_memory_usage=1610612736"]
    elif kind == "sentinel":
        primary = reserved_port()
        replacement = reserved_port()
        ports = [*ports, primary, replacement]
        env["DBUNK_NEXT_PRIMARY"] = str(replacement)
        flags += ["-p", f"127.0.0.1::{replacement}"]
        env["DBUNK_SENTINEL_SECRET"] = secrets.token_hex(20)
        variables = {
            "PRIMARY_PORT": str(primary),
            "NEXT_PORT": str(replacement),
            "PRIMARY_PASSWORD": secret,
            "SENTINEL_PASSWORD": env["DBUNK_SENTINEL_SECRET"],
        }
        flags += ["-p", f"127.0.0.1::{primary}", "--entrypoint", "sh"]
        cmd = [
            "-ec",
            """redis-server --port "$PRIMARY_PORT" --requirepass "$PRIMARY_PASSWORD" --daemonize yes
redis-server --port "$NEXT_PORT" --dir /tmp --requirepass "$PRIMARY_PASSWORD" --daemonize yes
cat > /tmp/sentinel.conf <<EOF
port 26379
requirepass $SENTINEL_PASSWORD
sentinel monitor dbunk 127.0.0.1 $PRIMARY_PORT 1
sentinel auth-pass dbunk $PRIMARY_PASSWORD
EOF
exec redis-server /tmp/sentinel.conf --sentinel""",
        ]
    elif kind == "redis-multi":
        # Three processes in one private network namespace. Each advertises
        # exactly the loopback port Docker publishes, including to other nodes.
        ports = []
        while len(ports) < 3:
            with socket.socket() as sock:
                port = 20000 + secrets.randbelow(20000)
                if port in ports or any(abs(p - port) == 10000 for p in ports):
                    continue
                try:
                    sock.bind(("127.0.0.1", port))
                except OSError:
                    continue
                ports.append(port)
                flags += ["-p", f"127.0.0.1:{port}:{port}"]
        variables = {"REDISCLI_AUTH": secret, "PORTS": " ".join(map(str, ports))}
        flags += ["--entrypoint", "sh"]
        cmd = [
            "-ec",
            """for p in $PORTS; do
  mkdir "/tmp/node-$p"
  redis-server --dir "/tmp/node-$p" --port "$p" --cluster-enabled yes --cluster-announce-ip 127.0.0.1 --requirepass "$REDISCLI_AUTH" --masterauth "$REDISCLI_AUTH" &
done
wait""",
        ]
    elif kind == "redis-json":
        variables = {"REDIS_ARGS": "--requirepass " + secret}
    elif kind.startswith("redis"):
        variables = {"REDISCLI_AUTH": secret}
        flags += ["--entrypoint", "sh"]
        settings = ""
        if tls:
            settings = "--port 0 --tls-port 6379 --tls-cert-file /tmp/tls.crt --tls-key-file /tmp/tls.key --tls-ca-cert-file /tmp/ca.crt --tls-auth-clients yes --tls-protocols TLSv1.2"
        if kind == "redis-cluster":
            settings = "--cluster-enabled yes --cluster-announce-ip 127.0.0.1 --cluster-config-file /tmp/nodes.conf"
        cmd = ["-ec", 'exec redis-server --requirepass "$REDISCLI_AUTH" ' + settings]
    elif kind.startswith("sqlserver"):
        variables = {
            "ACCEPT_EULA": "Y",
            "MSSQL_PID": "Developer",
            "MSSQL_SA_PASSWORD": secret,
            "MSSQL_MEMORY_LIMIT_MB": "2048",
        }
        flags += ["--platform", "linux/amd64"]
    elif kind.startswith("cassandra"):
        variables = {
            "MAX_HEAP_SIZE": "768M",
            "HEAP_NEWSIZE": "160M",
            "CASSANDRA_BROADCAST_RPC_ADDRESS": "127.0.0.1",
        }
        if mutual:
            variables["FIXTURE_STORE_PASS"] = secret
            flags += ["--entrypoint", "sh"]
            cmd = [
                "-ec",
                "keytool -importcert -noprompt -alias fixture -file /tmp/ca.crt -storetype PKCS12 -keystore /tmp/trust.p12 -storepass:env FIXTURE_STORE_PASS; chmod 644 /tmp/trust.p12; exec docker-entrypoint.sh cassandra -f",
            ]
        if kind == "cassandra-auth":
            variables["TEST_CQL_PASSWORD"] = secret
        else:
            env["DBUNK_FIXTURE_SECRET"] = ""
    for key in variables:
        flags += ["-e", key]
    with tempfile.TemporaryDirectory(prefix="dbunk-adapter-") as tmp:
        container = docker(
            "create", *flags, image, *cmd, env={**os.environ, **variables}
        )
        try:
            if tls:
                cert(tmp)
                if kind in ("sqlserver-tls", "sqlserver-strict-tls"):
                    cfg = Path(tmp) / "mssql.conf"
                    cfg.write_text(
                        "[network]\ntlscert = /tmp/tls.crt\ntlskey = /tmp/tls.key\ntlsprotocols = 1.2\nforceencryption = 1\n"
                    )
                    if kind == "sqlserver-strict-tls":
                        cfg.write_text(
                            cfg.read_text().replace("tlsprotocols = 1.2\n", "")
                        )
                    docker("cp", str(cfg), container + ":/var/opt/mssql/mssql.conf")
                if kind in ("mysql-tls", "sqlserver-tls", "sqlserver-strict-tls"):
                    (Path(tmp) / "tls.key").chmod(0o644)
                if kind == "clickhouse-tls":
                    cfg = Path(tmp) / "secure.xml"
                    verification = "strict" if mutual else "none"
                    cfg.write_text(f"""<clickhouse>
  <https_port>8443</https_port><tcp_port_secure>9440</tcp_port_secure>
  <openSSL><server>
    <certificateFile>/tmp/tls.crt</certificateFile><privateKeyFile>/tmp/tls.key</privateKeyFile>
    <caConfig>/tmp/ca.crt</caConfig><verificationMode>{verification}</verificationMode>
  </server></openSSL>
</clickhouse>""")
                    docker(
                        "cp",
                        str(cfg),
                        container + ":/etc/clickhouse-server/config.d/secure.xml",
                    )
                    (Path(tmp) / "tls.key").chmod(0o644)
                if kind == "cassandra-tls":
                    cfg = Path(tmp) / "cassandra.yaml"
                    docker("cp", container + ":/etc/cassandra/cassandra.yaml", str(cfg))
                    text = cfg.read_text()
                    start = text.index("\nclient_encryption_options:")
                    end = next(
                        i
                        for i in range(start + 1, len(text))
                        if text[i] == "\n" and text[i + 1 : i + 2].isalpha()
                    )
                    client_auth = (
                        f"require_client_auth: true\n    truststore: /tmp/trust.p12\n    truststore_password: {secret}"
                        if mutual
                        else "require_client_auth: false"
                    )
                    cfg.write_text(
                        text[:start]
                        + f"""
client_encryption_options:
    enabled: true
    optional: false
    keystore: /tmp/test.p12
    keystore_password: {secret}
    store_type: PKCS12
    {client_auth}
"""
                        + text[end:]
                    )
                    subprocess.run(
                        [
                            "openssl",
                            "pkcs12",
                            "-export",
                            "-inkey",
                            "tls.key",
                            "-in",
                            "tls.crt",
                            "-out",
                            "test.p12",
                            "-passout",
                            "env:PASS",
                        ],
                        env={**os.environ, "PASS": secret},
                        cwd=tmp,
                        check=True,
                        capture_output=True,
                    )
                    (Path(tmp) / "test.p12").chmod(0o644)
                    docker("cp", str(cfg), container + ":/etc/cassandra/cassandra.yaml")
                    docker(
                        "cp", str(Path(tmp) / "test.p12"), container + ":/tmp/test.p12"
                    )
                for file in ("tls.crt", "tls.key", "ca.crt"):
                    docker("cp", str(Path(tmp) / file), container + ":/tmp/" + file)
                env["DBUNK_CA"] = str(Path(tmp) / "ca.crt")
                if kind in ("sqlserver-tls", "sqlserver-strict-tls"):
                    other = Path(tmp) / "other"
                    other.mkdir()
                    cert(other)
                    roots = Path(tmp) / "roots.pem"
                    roots.write_bytes(
                        (other / "ca.crt").read_bytes()
                        + (Path(tmp) / "ca.crt").read_bytes()
                    )
                    env["DBUNK_CA"] = str(roots)
                if mutual or kind == "redis-tls":
                    env["DBUNK_CLIENT_CERT"] = str(Path(tmp) / "client.crt")
                    env["DBUNK_CLIENT_KEY"] = str(Path(tmp) / "client.key")
            if kind == "cassandra-auth":
                cfg = Path(tmp) / "cassandra.yaml"
                docker("cp", container + ":/etc/cassandra/cassandra.yaml", str(cfg))
                text = cfg.read_text()
                if "authenticator: AllowAllAuthenticator" not in text:
                    raise RuntimeError(
                        "Unexpected Cassandra authentication configuration"
                    )
                cfg.write_text(
                    text.replace(
                        "authenticator: AllowAllAuthenticator",
                        "authenticator: PasswordAuthenticator",
                    )
                )
                docker("cp", str(cfg), container + ":/etc/cassandra/cassandra.yaml")
            docker("start", container)
            mapped = [
                docker("port", container, str(p) + "/tcp").removeprefix("127.0.0.1:")
                for p in ports
            ]
            if not all(p.isdecimal() and 0 < int(p) < 65536 for p in mapped):
                raise RuntimeError("Unexpected loopback mapping")
            # SQL Server can miss its readiness line during emulated startup
            # when recovery emits more than a hundred messages between polls.
            tds = kind.startswith("sqlserver")
            for _ in range(240 if tds else 120):
                if docker("inspect", "-f", "{{.State.Running}}", container) != "true":
                    raise RuntimeError("Fixture exited during startup")
                logs = subprocess.run(
                    ["docker", "logs", "--tail", "1000" if tds else "100", container],
                    check=False,
                    capture_output=True,
                    text=True,
                )
                log = logs.stdout + logs.stderr
                if (
                    kind.startswith("postgres")
                    and "listening on IPv4 address" in log
                    and "init process complete" in log
                ):
                    break
                if kind == "sentinel" and "+monitor master dbunk" in log:
                    break
                if kind == "redis-multi":
                    if log.count("Ready to accept connections") >= 3:
                        break
                elif kind.startswith("redis") and "Ready to accept connections" in log:
                    break
                if (
                    kind in ("mysql", "mysql-tls", "mariadb")
                    and "ready for connections" in log
                    and "port: 3306" in log
                ):
                    break
                # The listener can start before the first-run SA credential
                # and tempdb are usable. Check inside our disposable instance.
                if tds and "Recovery is complete" in log:
                    ready = docker(
                        "exec",
                        container,
                        "sh",
                        "-ec",
                        'export SQLCMDPASSWORD="$MSSQL_SA_PASSWORD"; '
                        'exec /opt/mssql-tools18/bin/sqlcmd -S 127.0.0.1 -U sa -d tempdb -C -l 4 -b -h -1 -W -Q "SET NOCOUNT ON; SELECT 1"',
                        check=False,
                        timeout=10,
                    )
                    if ready == "1":
                        break
                if kind.startswith("cassandra") and "Startup complete" in log:
                    break
                if (
                    kind.startswith("clickhouse")
                    and docker(
                        "exec",
                        container,
                        "sh",
                        "-ec",
                        'clickhouse-client --user "$CLICKHOUSE_USER" --password "$CLICKHOUSE_PASSWORD" -q "SELECT 1"',
                        check=False,
                        timeout=10,
                    )
                    == "1"
                ):
                    break
                time.sleep(1)
            else:
                raise RuntimeError("Fixture startup timed out")
            if kind.startswith("postgres"):
                docker(
                    "exec",
                    container,
                    "psql",
                    "-U",
                    "dbunk",
                    "-d",
                    "postgres",
                    "-v",
                    "ON_ERROR_STOP=1",
                    "-c",
                    "CREATE TABLE public.shape_source(id int PRIMARY KEY,amount numeric(18,4),label text,score integer DEFAULT 7,tags text[],due date DEFAULT '2024-02-29',flags jsonb DEFAULT '{}'::jsonb); CREATE INDEX ix_hash ON public.shape_source USING hash (id); CREATE TABLE public.shape_target(id int PRIMARY KEY,amount numeric(10,2)); CREATE INDEX ix_amount ON public.shape_source(amount DESC); ALTER TABLE public.shape_source ADD CONSTRAINT qty_ok CHECK (id >= 0 AND id < 100); "
                    "CREATE TABLE public.stream_source AS SELECT id, CASE WHEN id % 2 = 0 THEN '雪' END AS label FROM generate_series(1,50001) AS id; "
                    "CREATE TABLE public.stream_target(id int PRIMARY KEY, label text); "
                    "CREATE TABLE public.stream_copy(id int PRIMARY KEY, label text); "
                    "CREATE SCHEMA db_source; CREATE SCHEMA db_target; "
                    "CREATE TABLE db_source.parent(id int PRIMARY KEY); CREATE TABLE db_target.parent(id int PRIMARY KEY); "
                    "CREATE TABLE db_source.child(id int PRIMARY KEY, parent_id int, CONSTRAINT fk_parent FOREIGN KEY(parent_id) REFERENCES db_source.parent(id) ON DELETE RESTRICT); "
                    "CREATE TABLE db_target.child(id int PRIMARY KEY, parent_id int)",
                )
            if kind == "postgres-tls":
                if mutual:
                    docker(
                        "exec",
                        "--user",
                        "postgres",
                        container,
                        "sh",
                        "-ec",
                        'sed -i "1i hostssl postgres dbunk all scram-sha-256 clientcert=verify-full" "$PGDATA/pg_hba.conf"',
                    )
                # Force denial before a password exchange, including for the
                # native Allow probe. Only this fixture's fresh cluster is affected.
                docker(
                    "exec",
                    "--user",
                    "postgres",
                    container,
                    "sh",
                    "-ec",
                    'sed -i "1i hostnossl postgres dbunk all reject" "$PGDATA/pg_hba.conf"; pg_ctl reload -D "$PGDATA"',
                )
            if kind == "mysql":
                # Test both the default caching_sha2 account and a server
                # that switches plugins after the initial greeting.
                public = Path(tmp) / "mysql-public.pem"
                docker("cp", container + ":/var/lib/mysql/public_key.pem", str(public))
                env["DBUNK_MYSQL_KEY"] = str(public)
                docker(
                    "exec",
                    container,
                    "sh",
                    "-ec",
                    """MYSQL_PWD="$MYSQL_ROOT_PASSWORD" mysql -uroot -e "CREATE USER 'dbunk_sha'@'%' IDENTIFIED WITH sha256_password BY '$MYSQL_PASSWORD'; GRANT SELECT ON dbunk.* TO 'dbunk_sha'@'%'; FLUSH PRIVILEGES" """,
                )
            if kind == "mariadb":
                docker(
                    "exec",
                    container,
                    "sh",
                    "-ec",
                    """MYSQL_PWD="$MYSQL_ROOT_PASSWORD" mariadb -u root -e "INSTALL SONAME 'auth_ed25519'; ALTER USER 'dbunk'@'%' IDENTIFIED VIA ed25519 USING PASSWORD('$MYSQL_PASSWORD')" """,
                )
            if kind == "mysql-tls" and mutual:
                docker(
                    "exec",
                    container,
                    "sh",
                    "-ec",
                    """MYSQL_PWD="$MYSQL_ROOT_PASSWORD" mysql -u root -e "ALTER USER 'dbunk'@'%' REQUIRE X509" """,
                )
            if kind == "cassandra-auth":
                # Bootstrap a fresh fixture role after the default system role is created.
                for _ in range(30):
                    ready = docker(
                        "exec",
                        container,
                        "sh",
                        "-ec",
                        """cqlsh -u cassandra -p cassandra -e "CREATE ROLE IF NOT EXISTS dbunk WITH PASSWORD = '$TEST_CQL_PASSWORD' AND LOGIN = true AND SUPERUSER = true" && echo ready""",
                        check=False,
                        timeout=15,
                    )
                    if ready == "ready":
                        break
                    time.sleep(1)
                else:
                    raise RuntimeError("Could not initialize the disposable role")
            if kind.startswith("clickhouse"):
                docker(
                    "exec",
                    container,
                    "sh",
                    "-ec",
                    'clickhouse-client --user "$CLICKHOUSE_USER" --password "$CLICKHOUSE_PASSWORD" -q "SYSTEM FLUSH LOGS"',
                )
            if kind == "redis-multi":
                nodes = [f"127.0.0.1:{p}" for p in ports]
                result = docker(
                    "exec",
                    container,
                    "redis-cli",
                    "--cluster",
                    "create",
                    *nodes,
                    "--cluster-yes",
                    timeout=30,
                )
                if "All 16384 slots covered" not in result:
                    raise RuntimeError("Incomplete Redis cluster")
                for _ in range(30):
                    if all(
                        "cluster_state:ok"
                        in docker(
                            "exec",
                            container,
                            "redis-cli",
                            "-p",
                            str(p),
                            "CLUSTER",
                            "INFO",
                        )
                        for p in ports
                    ):
                        break
                    time.sleep(0.5)
                else:
                    raise RuntimeError("Redis Cluster did not converge")
            if kind == "sentinel":
                env["DBUNK_REDIS_PEERS"] = ",".join(
                    f"127.0.0.1:{port}=127.0.0.1:{published}"
                    for port, published in zip(ports[1:], mapped[1:], strict=True)
                )
            if kind in ("redis", "redis8"):
                docker(
                    "exec", container, "sh", "-ec",
                    'redis-cli ACL SETUSER watcher on ">$REDISCLI_AUTH" "~*" "+@all" -eval -eval_ro',
                )
            if kind == "redis-cluster":
                announced = reserved_port()
                env["DBUNK_REDIS_PEERS"] = f"127.0.0.1:{announced}=127.0.0.1:{mapped[0]}"
                docker(
                    "exec",
                    container,
                    "redis-cli",
                    "CONFIG",
                    "SET",
                    "cluster-announce-port",
                    str(announced),
                )
                docker(
                    "exec",
                    container,
                    "redis-cli",
                    "CLUSTER",
                    "ADDSLOTSRANGE",
                    "0",
                    "16383",
                )
                time.sleep(3)
            if kind == "mysql-tls":
                other = Path(tmp) / "untrusted"
                other.mkdir()
                cert(other)
                env["DBUNK_OTHER_CA"] = str(other / "ca.crt")
            if args.relational_helpers:
                if kind.startswith("clickhouse"):
                    env["DBUNK_TCP_PORT"] = str(mapped[1])
                run_helpers(binary, kind, mapped[0], env, secret)
                return
            for i, probe in enumerate(probes):
                if probe == "mysql-route":
                    mysql_route(binary, mapped[0], env, secret)
                    continue
                if probe == "cassandra-bundle":
                    cert(tmp)
                    node = docker(
                        "exec",
                        container,
                        "sh",
                        "-ec",
                        'cqlsh -u dbunk -p "$TEST_CQL_PASSWORD" -e "SELECT host_id FROM system.local"',
                    )
                    host_id = re.search(
                        r"[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}", node
                    )
                    if not host_id:
                        raise RuntimeError("Missing disposable Cassandra host ID")
                    asyncio.run(
                        check_bundle(
                            Path(tmp),
                            host_id.group(),
                            int(mapped[0]),
                            lambda path, probe=probe: run_probe(
                                binary,
                                probe,
                                mapped[0],
                                {**env, "DBUNK_CQL_BUNDLE": str(path)},
                                secret,
                            ),
                        )
                    )
                    continue
                probe_env = env
                if probe == "sqlserver-ae":
                    docker(
                        "exec",
                        container,
                        "sh",
                        "-ec",
                        'export SQLCMDPASSWORD="$MSSQL_SA_PASSWORD"; exec /opt/mssql-tools18/bin/sqlcmd -S 127.0.0.1 -U sa -d master -C -l 4 -b -Q "CREATE DATABASE dbunk_ae"',
                    )
                    probe_env = prepare(Path(tmp), mapped[0], env, secret)
                result = run_probe(
                    binary, probe, mapped[min(i, len(mapped) - 1)], probe_env, secret
                )
                if kind == "sentinel" and not result.returncode:
                    for port in (primary, replacement):
                        missed = docker(
                            "exec",
                            container,
                            "sh",
                            "-ec",
                            f'REDISCLI_AUTH="$PRIMARY_PASSWORD" redis-cli -p {port} EXISTS withheld',
                        )
                        if missed != "0":
                            raise RuntimeError(
                                "A withheld command was executed during a primary change"
                            )
                    print("sentinel change without replay PASS", flush=True)
                if kind == "redis-multi" and not result.returncode:
                    sizes = [
                        int(
                            docker(
                                "exec", container, "redis-cli", "-p", str(p), "DBSIZE"
                            )
                        )
                        for p in ports
                    ]
                    if sorted(sizes) != [0, 1, 1]:
                        raise RuntimeError(
                            "Redis keys did not land on distinct primaries"
                        )
                    print("redis-multi distribution PASS", flush=True)
        finally:
            docker("rm", "-f", "-v", container)


def checked(kind):
    try:
        run(kind, args.binary)
    except (OSError, RuntimeError, subprocess.SubprocessError) as error:
        print(kind, "FAIL", str(error), flush=True)
        failures.append(kind)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--binary",
        type=Path,
        default=ROOT / "backend/target/debug/examples/adapter_probe",
    )
    parser.add_argument("--accept-sql-server-eula", action="store_true")
    parser.add_argument(
        "--relational-helpers",
        action="store_true",
        help="Run the relational helper tests instead of the application probes",
    )
    parser.add_argument("fixtures", nargs="*")
    args = parser.parse_args()
    if args.relational_helpers:
        allowed = [
            "postgres", "postgres-tls", "postgres-mtls",
            "mysql", "mysql-tls", "mysql-mtls", "mariadb",
            "clickhouse", "clickhouse-tls",
        ]
        args.fixtures = args.fixtures or allowed
        if not set(args.fixtures) <= set(allowed):
            parser.error("Choose a PostgreSQL, MySQL, MariaDB or ClickHouse server fixture with --relational-helpers")
        args.binary = relational_tests()
    if not args.binary.is_file():
        parser.error("Build the adapter_probe example first")
    kinds = args.fixtures or [
        k for k in CASES if not k.startswith("sqlserver") or args.accept_sql_server_eula
    ]
    if (
        any(k.startswith("sqlserver") for k in kinds)
        and not args.accept_sql_server_eula
    ):
        parser.error("SQL Server requires EULA acceptance")
    if not set(kinds) <= CASES.keys():
        parser.error("Unknown fixture")
    failures = []
    with ThreadPoolExecutor(max_workers=2) as pool:
        list(pool.map(checked, kinds))
    raise SystemExit(int(bool(failures)))
