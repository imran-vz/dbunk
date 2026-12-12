"""Create a database-specific test key for the disposable JDBC probe."""

import hashlib
import secrets
import struct
import subprocess
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
DRIVER = ROOT / "backend/vendor/mssql-jdbc/mssql-jdbc.jar"


def prepare(directory, port, env, secret):
    if (
        hashlib.sha256(DRIVER.read_bytes()).hexdigest()
        != "68d62bf746aebd53379d85d98dcf52f71c1ea959341f3e649bd15eedd43964a6"
    ):
        raise RuntimeError("JDBC package checksum failed")
    java = (
        Path(
            subprocess.check_output(["/usr/libexec/java_home", "-F"], text=True).strip()
        )
        / "bin"
    )
    key = directory / "fixture.jks"
    password = secrets.token_hex(24)
    alias = "dbunk-fixture"
    subprocess.run(
        [
            java / "keytool",
            "-genkeypair",
            "-alias",
            alias,
            "-keyalg",
            "RSA",
            "-keysize",
            "2048",
            "-dname",
            "CN=dbunk-fixture",
            "-validity",
            "2",
            "-keystore",
            key,
            "-storetype",
            "JKS",
            "-storepass:env",
            "DBUNK_AE_PASS",
            "-keypass:env",
            "DBUNK_AE_PASS",
        ],
        env={"DBUNK_AE_PASS": password},
        capture_output=True,
        timeout=30,
        check=True,
    )
    fields = [
        "127.0.0.1",
        port,
        "dbunk_ae",
        "sa",
        secret,
        "localhost",
        env["DBUNK_CA"],
        str(key),
        password,
        alias,
        "0",
        "dbunk-test",
        "ReadWrite",
        "",
        "sql",
        "dbunk-fixture",
        "8192",
        "30",
    ]
    frames = b"".join(struct.pack(">I", len(f)) + f for f in map(str.encode, fields))
    result = subprocess.run(
        [
            java / "java",
            "-Xmx256m",
            "-cp",
            DRIVER,
            "--source",
            "17",
            ROOT / "tools/native/AlwaysEncryptedFixture.java",
            ROOT / "backend/src/backend/remote/sql_server/AlwaysEncrypted.java",
        ],
        input=frames,
        check=False,
        env={},
        capture_output=True,
        timeout=60,
        cwd=directory,
    )
    if result.returncode or result.stdout != b"K":
        raise RuntimeError(
            result.stderr.decode(errors="replace")[-700:]
            .replace(secret, "[redacted]")
            .replace(password, "[redacted]")
        )
    return {**env, "DBUNK_AE_PASS": password, "DBUNK_AE_FILE": str(key)}
