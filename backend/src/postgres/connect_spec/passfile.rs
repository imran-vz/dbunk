//! Explicit PostgreSQL password files only. One route group reads one file
//! snapshot, retains at most nine selected entries and drops every other row.
//! The selected credentials never become part of the stored connection.
use super::{alternates, ResolvedPostgresConnectSpec as Spec};
use std::path::Path;
use zeroize::Zeroizing;

const FILE_LIMIT: usize = 1024 * 1024;
const LINE_LIMIT: usize = 16 * 1024;
const PASSWORD_LIMIT: usize = 4096;
const INVALID: &str =
    "Invalid PostgreSQL password file. Use UTF-8 and escape colons and backslashes";
const PERMISSIONS: &str =
    "Use a regular PostgreSQL password file owned by you with mode 0600 or 0400, without a symlink";
const NO_MATCH: &str =
    "No password file entry matches this PostgreSQL host, port, database and user";
const MISSING: &str =
    "A matching PostgreSQL password file entry must contain a password of 1 to 4096 bytes";
const UNAVAILABLE: &str = "Could not read the selected PostgreSQL password file";
const TOO_LARGE: &str = "Use a PostgreSQL password file up to 1 MiB with lines up to 16 KiB";

pub(crate) fn validate_path(path: &str) -> Result<(), &'static str> {
    if !cfg!(unix) {
        return Err("Explicit PostgreSQL password files require Unix file permission checks");
    }
    if path.len() > 4096
        || path.trim() != path
        || !Path::new(path).is_absolute()
        || path.chars().any(char::is_control)
    {
        return Err("Use an absolute path of up to 4096 bytes for the PostgreSQL password file");
    }
    Ok(())
}

pub(super) fn validate_login(
    host: &str,
    database: &str,
    user: &str,
    password: &str,
) -> Result<(), &'static str> {
    if !password.is_empty() {
        return Err("Choose either a PostgreSQL password file or an inline password");
    }
    if [host, database, user]
        .iter()
        .any(|s| s.trim().is_empty() || s.chars().any(char::is_control))
        || (!host.starts_with('/') && rustls_pki_types::ServerName::try_from(host).is_err())
    {
        return Err("Set an explicit PostgreSQL host, database and user for the password file");
    }
    Ok(())
}

#[cfg(unix)]
fn read(path: &str) -> Result<Zeroizing<String>, &'static str> {
    use std::io::Read;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    validate_path(path)?;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|_| UNAVAILABLE)?;
    let metadata = file.metadata().map_err(|_| UNAVAILABLE)?;
    if !metadata.is_file()
        || metadata.uid() != unsafe { libc::geteuid() }
        || !matches!(metadata.mode() & 0o7777, 0o600 | 0o400)
    {
        return Err(PERMISSIONS);
    }
    if metadata.len() > FILE_LIMIT as u64 {
        return Err(TOO_LARGE);
    }
    let mut bytes = Zeroizing::new(Vec::with_capacity(metadata.len() as usize));
    file.take((FILE_LIMIT + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|_| UNAVAILABLE)?;
    if bytes.len() > FILE_LIMIT {
        return Err(TOO_LARGE);
    }
    if bytes.len() as u64 != metadata.len() {
        return Err(UNAVAILABLE);
    }
    let text = std::str::from_utf8(&bytes).map_err(|_| INVALID)?;
    Ok(Zeroizing::new(text.to_owned()))
}

#[cfg(not(unix))]
fn read(_: &str) -> Result<Zeroizing<String>, &'static str> {
    Err(PERMISSIONS)
}

// Keep the escaped spelling until after distinguishing wildcard * from \*.
fn field<'a>(input: &mut &'a str) -> Option<&'a str> {
    let mut escaped = false;
    for (i, b) in input.bytes().enumerate() {
        if !escaped && b == b':' {
            let value = &input[..i];
            *input = &input[i + 1..];
            return Some(value);
        }
        escaped = !escaped && b == b'\\';
    }
    None
}

fn matches_field(raw: &str, expected: &str) -> bool {
    if raw == "*" {
        return true;
    }
    let mut chars = raw.chars();
    let mut expected = expected.chars();
    while let Some(ch) = chars.next() {
        let actual = if ch == '\\' { chars.next() } else { Some(ch) };
        if actual.is_none() || actual != expected.next() {
            return false;
        }
    }
    expected.next().is_none()
}

fn lookup(
    text: &str,
    host: &str,
    port: u16,
    database: &str,
    user: &str,
) -> Result<Zeroizing<String>, &'static str> {
    let port = port.to_string();
    for mut line in text.lines() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if ![host, &port, database, user]
            .iter()
            .all(|s| field(&mut line).is_some_and(|part| matches_field(part, s)))
        {
            continue;
        }
        let mut password = Zeroizing::new(String::with_capacity(line.len()));
        let mut chars = line.chars();
        while let Some(ch) = chars.next() {
            match ch {
                ':' => return Err(INVALID),
                '\\' => password.push(chars.next().ok_or(INVALID)?),
                _ => password.push(ch),
            }
        }
        if password.is_empty() || password.len() > PASSWORD_LIMIT {
            return Err(MISSING);
        }
        return Ok(password);
    }
    Err(NO_MATCH)
}

struct Entry {
    host: String,
    port: u16,
    password: Result<Zeroizing<String>, &'static str>,
}

pub(super) struct Passwords {
    user: String,
    database: String,
    entries: Vec<Entry>,
}

impl Passwords {
    pub(super) async fn load(spec: &Spec, path: &str) -> Result<Self, &'static str> {
        let path = path.to_owned();
        let mut endpoints = vec![(spec.host.clone(), spec.port)];
        if let Some(alternate) = &spec.driver_options.alternate_hosts {
            for (host, port) in alternates(alternate, spec.port).map_err(|_| NO_MATCH)? {
                endpoints.push((host.to_owned(), port));
            }
        }
        let database = spec.database.clone();
        let user = spec.user.clone();
        tokio::task::spawn_blocking(move || {
            let text = read(&path)?;
            Self::parse(&text, endpoints, database, user)
        })
        .await
        .map_err(|_| UNAVAILABLE)?
    }

    fn parse(
        text: &str,
        endpoints: Vec<(String, u16)>,
        database: String,
        user: String,
    ) -> Result<Self, &'static str> {
        for line in text.lines() {
            if line.len() > LINE_LIMIT {
                return Err(TOO_LARGE);
            }
            if line.contains(['\r', '\0']) {
                return Err(INVALID);
            }
        }
        // A missing entry on an unreachable host must not prevent failover.
        // Once a socket succeeds, a missing or invalid login is terminal.
        let entries = endpoints
            .into_iter()
            .map(|(host, port)| Entry {
                password: lookup(text, &host, port, &database, &user),
                host,
                port,
            })
            .collect();
        Ok(Self {
            database,
            user,
            entries,
        })
    }

    pub(super) fn bind(&self, selected: &mut Spec) -> Result<(), &'static str> {
        if selected.database != self.database
            || selected.user != self.user
            || !selected.password.is_empty()
        {
            return Err(NO_MATCH);
        }
        let login = self
            .entries
            .iter()
            .find(|entry| entry.host == selected.host && entry.port == selected.port)
            .ok_or(NO_MATCH)?;
        selected.password = login.password.as_ref().map_err(|e| *e)?.as_str().to_owned();
        Ok(())
    }
}

/// A tool reconnects to a single numeric peer. Libpq matches the explicit
/// --host argument (the TLS name), not PGHOSTADDR. Give it only the credential
/// already selected using the logical route, never the original password file.
pub(crate) struct ToolPassword(Zeroizing<String>);

impl ToolPassword {
    pub(crate) fn selected(spec: &Spec) -> Result<Option<Self>, &'static str> {
        if spec.driver_options.passfile.is_none() {
            return Ok(None);
        }
        let host = spec.tls.server_name.as_str();
        if spec.password.is_empty()
            || host.is_empty()
            || host.starts_with('/')
            || host.starts_with('@')
            || host.contains(',')
            || host.chars().any(char::is_control)
        {
            return Err(NO_MATCH);
        }
        let mut record = Zeroizing::new(String::with_capacity(LINE_LIMIT));
        for field in [
            host,
            &spec.port.to_string(),
            &spec.database,
            &spec.user,
            &spec.password,
        ] {
            if !record.is_empty() {
                record.push(':');
            }
            for c in field.chars() {
                if matches!(c, ':' | '\\' | '*' | '#') {
                    record.push('\\');
                }
                record.push(c);
            }
        }
        record.push('\n');
        if record.len() > LINE_LIMIT {
            return Err(TOO_LARGE);
        }
        Ok(Some(Self(record)))
    }

    #[cfg(unix)]
    pub(crate) fn install(
        &self,
        home: &Path,
        command: &mut std::process::Command,
    ) -> std::io::Result<()> {
        use std::io::Write;
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        std::fs::set_permissions(home, std::fs::Permissions::from_mode(0o700))?;
        let path = home.join("selected-login");
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        file.write_all(self.0.as_bytes())?;
        file.flush()?;
        command.env_remove("PGPASSWORD").env("PGPASSFILE", path);
        Ok(())
    }

    #[cfg(not(unix))]
    pub(crate) fn install(&self, _: &Path, _: &mut std::process::Command) -> std::io::Result<()> {
        Err(std::io::ErrorKind::Unsupported.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_matching_record_honors_escapes_whitespace_and_literal_asterisks() {
        let text = concat!(
            "#db:5432:orders:app:ignore\r\n",
            "db:5433:orders:app:other-port\r\n",
            "db:5432:orders:app:  p\\:a\\\\ss  \r\n",
            "db:5432:orders:app:later\n",
            "2001\\:db8\\:\\:1:*:orders:app:ipv6\n",
            "db:*:\\*:app:literal\n",
            "/private/socket:5432:ord\\:ers:a\\\\b:socket\n",
            "*:*:*:*:fallback"
        );
        for (host, port, db, user, expected) in [
            ("db", 5432, "orders", "app", r"  p:a\ss  "),
            ("db", 5433, "orders", "app", "other-port"),
            ("db", 5432, "*", "app", "literal"),
            ("db", 5432, "orders", "other", "fallback"),
            ("db", 5432, "elsewhere", "app", "fallback"),
            ("2001:db8::1", 6432, "orders", "app", "ipv6"),
            ("/private/socket", 5432, "ord:ers", r"a\b", "socket"),
        ] {
            assert_eq!(
                lookup(text, host, port, db, user).unwrap().as_str(),
                expected
            );
        }
    }

    #[test]
    fn malformed_selected_entries_never_fall_through_or_print_the_value() {
        for invalid in [
            String::new(),
            "SECRET:colon".into(),
            "SECRET\\".into(),
            "x".repeat(PASSWORD_LIMIT + 1),
        ] {
            let text = format!("h:5432:d:u:{invalid}\n*:*:*:*:fallback");
            let result = lookup(&text, "h", 5432, "d", "u");
            assert!(result.is_err_and(|message| !message.contains("SECRET")));
        }
        for invalid in [
            "x".repeat(LINE_LIMIT + 1),
            "h:1:d:u:x\0y".into(),
            "h:1:d:u:x\ry".into(),
        ] {
            assert!(Passwords::parse(&invalid, vec![], "d".into(), "u".into()).is_err());
        }
    }

    #[cfg(unix)]
    #[test]
    fn refuses_symlinks_insecure_modes_and_unbounded_files() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("input");
        let path = file.to_str().unwrap();
        std::fs::write(&file, b"test").unwrap();
        for mode in [0o644, 0o640, 0o777] {
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(mode)).unwrap();
            assert!(read(path).is_err());
        }
        for mode in [0o400, 0o600] {
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(mode)).unwrap();
            assert_eq!(read(path).unwrap().as_str(), "test");
        }
        let link = dir.path().join("link");
        symlink(&file, &link).unwrap();
        assert!(read(link.to_str().unwrap()).is_err());
        assert!(read(dir.path().to_str().unwrap()).is_err());
        std::fs::File::create(&file)
            .unwrap()
            .set_len(FILE_LIMIT as u64 + 1)
            .unwrap();
        assert!(read(path).is_err());
    }
}
