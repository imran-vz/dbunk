use super::Endpoint;
use crate::dispatch::transport::read_pem;
use sha2::{Digest, Sha256};
use std::{fs::OpenOptions, io::Write, path::Path, process::Stdio};
use tempfile::TempDir;
use tokio::process::Command;

pub(super) const JDK: &str = "Always Encrypted requires a local JDK 17 or newer";
const PREPARE: &str = "Could not prepare the private Always Encrypted workspace";
const DRIVER: &[u8] = include_bytes!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/vendor/mssql-jdbc/mssql-jdbc.jar"
));
const DRIVER_SHA256: &str = "68d62bf746aebd53379d85d98dcf52f71c1ea959341f3e649bd15eedd43964a6";
const SOURCE: &str = include_str!("../AlwaysEncrypted.java");

pub(super) struct Workspace {
    pub(super) directory: TempDir,
    pub(super) keystore: &'static str,
    pub(super) ca: &'static str,
}

impl Workspace {
    pub(super) async fn prepare(endpoint: &Endpoint) -> Result<Self, String> {
        let local = match (
            &endpoint.sql_keystore,
            &endpoint.sql_keystore_sha256,
            &endpoint.sql_vault_key,
        ) {
            (Some(path), Some(pin), None) => Some((path.clone(), pin.clone())),
            (None, None, Some(_)) => None,
            _ => return Err("Choose one pinned Always Encrypted key provider".into()),
        };
        let ca = endpoint.ca_path.clone();
        tokio::task::spawn_blocking(move || {
            Self::snapshot(
                local
                    .as_ref()
                    .map(|(path, pin)| (path.as_str(), pin.as_str())),
                ca.as_deref(),
            )
        })
        .await
        .map_err(|_| PREPARE)?
    }

    fn key_file(path: &str, pin: &str) -> Result<(&'static str, Vec<u8>), String> {
        if !Path::new(path).is_absolute() {
            return Err("Choose an absolute keystore path".into());
        }
        let keystore = match Path::new(path).extension().and_then(|s| s.to_str()) {
            Some(s) if s.eq_ignore_ascii_case("jks") => "keys.jks",
            Some(s) if s.eq_ignore_ascii_case("p12") || s.eq_ignore_ascii_case("pfx") => "keys.p12",
            _ => return Err("Choose a JKS or PKCS#12 keystore".into()),
        };
        let bytes = read_pem(path).map_err(|_| "Could not read the Always Encrypted keystore")?;
        if bytes.is_empty() || !format!("{:x}", Sha256::digest(&bytes)).eq_ignore_ascii_case(pin) {
            return Err("The Always Encrypted keystore changed. Review and save it again".into());
        }
        Ok((keystore, bytes))
    }

    pub(super) fn snapshot(local: Option<(&str, &str)>, ca: Option<&str>) -> Result<Self, String> {
        if format!("{:x}", Sha256::digest(DRIVER)) != DRIVER_SHA256 {
            return Err("The bundled SQL Server JDBC driver failed its integrity check".into());
        }
        let mut builder = tempfile::Builder::new();
        builder.prefix("dbunk-jdbc-");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(std::fs::Permissions::from_mode(0o700));
        }
        let directory = builder.tempdir().map_err(|_| PREPARE)?;
        let write = |name: &str, bytes: &[u8]| -> Result<(), String> {
            let mut options = OpenOptions::new();
            options.create_new(true).write(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            options
                .open(directory.path().join(name))
                .and_then(|mut file| file.write_all(bytes))
                .map_err(|_| PREPARE.to_owned())
        };
        write("AlwaysEncrypted.java", SOURCE.as_bytes())?;
        write("mssql-jdbc.jar", DRIVER)?;
        // Use only the bytes that matched the saved digest. Never give the
        // JVM a path to the original file or copy a password to disk.
        let keystore = if let Some((path, pin)) = local {
            let (keystore, bytes) = Self::key_file(path, pin)?;
            write(keystore, &bytes)?;
            keystore
        } else {
            "AZURE_KEY_VAULT"
        };
        let ca = if let Some(path) = ca {
            let certs = read_pem(path).map_err(|_| "Could not read the SQL Server CA")?;
            if certs.is_empty() {
                return Err("The SQL Server CA file is empty".into());
            }
            write("ca.pem", &certs)?;
            "ca.pem"
        } else {
            ""
        };
        Ok(Self {
            directory,
            keystore,
            ca,
        })
    }
}

#[cfg(target_os = "macos")]
async fn java_home() -> Result<std::path::PathBuf, String> {
    use tokio::io::AsyncReadExt;
    // Calling the java stub without a JDK can prompt a system installation.
    // Ask the system selector for a matching installation first, fail fast,
    // and pin that selection without inheriting JAVA_HOME or Java options.
    let resolve = async {
        let mut child = Command::new("/usr/libexec/java_home")
            .env_clear()
            .current_dir("/")
            .arg("-F")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|_| JDK)?;
        let mut home = String::new();
        child
            .stdout
            .take()
            .ok_or(JDK)?
            .take(4097)
            .read_to_string(&mut home)
            .await
            .map_err(|_| JDK)?;
        if home.len() > 4096 || !child.wait().await.map_err(|_| JDK)?.success() {
            return Err(JDK);
        }
        let home = home.trim_end_matches(['\r', '\n']);
        let path = Path::new(home);
        if !path.is_absolute()
            || home.chars().any(char::is_control)
            || !path.join("bin/java").is_file()
            || !path.join("bin/javac").is_file()
        {
            return Err(JDK);
        }
        let mut release = String::new();
        tokio::fs::File::open(path.join("release"))
            .await
            .map_err(|_| JDK)?
            .take(65536)
            .read_to_string(&mut release)
            .await
            .map_err(|_| JDK)?;
        let major = release
            .lines()
            .find_map(|line| line.strip_prefix("JAVA_VERSION="))
            .and_then(|version| {
                version
                    .trim_matches('"')
                    .split(['.', '-', '+'])
                    .next()?
                    .parse::<u32>()
                    .ok()
            });
        if !matches!(major, Some(17..)) {
            return Err(JDK);
        }
        Ok(path.to_owned())
    };
    tokio::time::timeout(std::time::Duration::from_secs(3), resolve)
        .await
        .map_err(|_| JDK)?
        .map_err(str::to_owned)
}

pub(super) async fn launcher(endpoint: &Endpoint) -> Result<Command, String> {
    #[cfg(target_os = "macos")]
    {
        let mut command = runtime(endpoint);
        command.env("JAVA_HOME", java_home().await?);
        Ok(command)
    }
    #[cfg(not(target_os = "macos"))]
    {
        if endpoint.sql_kerberos {
            return Err("SQL Server Kerberos requires macOS".into());
        }
        Ok(runtime(endpoint))
    }
}

pub(super) fn runtime(endpoint: &Endpoint) -> Command {
    use crate::TlsVersion::{V12, V13};
    let mut command = Command::new("/usr/bin/java");
    command.env_clear();
    // Each connection has a separate JVM. Set the exact JSSE offer before
    // class loading, since a version-specific SSLContext can allow older TLS.
    match (endpoint.tls_min_version, endpoint.tls_max_version) {
        (None, None) => {}
        (Some(V13), _) => {
            command.arg("-Djdk.tls.client.protocols=TLSv1.3");
        }
        (_, Some(V12)) => {
            command.arg("-Djdk.tls.client.protocols=TLSv1.2");
        }
        _ => {
            command.arg("-Djdk.tls.client.protocols=TLSv1.3,TLSv1.2");
        }
    }
    if endpoint.sql_kerberos {
        // OpenJDK consults the system GSS provider, never a profile-provided
        // library or ticket cache. Keep the JVM's interactive login disabled.
        command.args([
            "-Dsun.security.jgss.native=true",
            "-Dsun.security.jgss.lib=/System/Library/Frameworks/GSS.framework/GSS",
            "-Dsun.security.jgss.mechanism=1.2.840.113554.1.2.2",
            "-Djavax.security.auth.useSubjectCredsOnly=true",
        ]);
    }
    // Restrict class loading and prevent diagnostic files containing query
    // or key material. No shell, user-supplied strings or inherited JVM options.
    command
        .args([
            "-Xmx256m",
            "-XX:+DisableAttachMechanism",
            "-XX:-UsePerfData",
            "-XX:-CreateCoredumpOnCrash",
            "-XX:-HeapDumpOnOutOfMemoryError",
            "-XX:ErrorFile=/dev/null",
            "-Dfile.encoding=UTF-8",
            "-Dsun.net.client.defaultConnectTimeout=5000",
            "-Dsun.net.client.defaultReadTimeout=8000",
            "-Djava.io.tmpdir=.",
            "-Duser.home=.",
            "-Djava.util.logging.config.file=/dev/null",
            "-cp",
            "mssql-jdbc.jar",
            "--source",
            "17",
            "AlwaysEncrypted.java",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    command
}
