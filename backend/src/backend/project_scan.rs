//! Find database URLs in a project folder's env files. The scan reads a
//! bounded set of regular files once, on request, and never follows links,
//! expands variables, runs a tool or opens a connection. Passwords stay
//! inside each candidate until the user saves it; no value, file content or
//! parse detail that could carry a secret reaches a label or a message.
use super::{
    connection_provider::{self as provider, Provider, Recognition, Route},
    connection_string,
    connection_uri::{
        parse_postgres_connection, ParsedPostgresService, ParsedPostgresUri, PostgresImport,
    },
    DevelopmentDriverOptions, DevelopmentEngineConnection as Form, DevelopmentEnvironment,
    DevelopmentPostgresConnection, DevelopmentSafeMode, DevelopmentTlsMode, DevelopmentTlsOptions,
};
use std::{
    collections::HashMap,
    fs,
    io::Read,
    path::{Path, PathBuf},
};

const MAX_FILE_BYTES: u64 = 256 * 1024;
const MAX_FILES: usize = 64;
const MAX_FILES_PER_FOLDER: usize = 16;
const MAX_WORKSPACES: usize = 32;
const MAX_LINES: usize = 4000;
pub const MAX_CANDIDATES: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    /// Can be added and is selected by default.
    Ready,
    /// Can be added, but the address is private to the provider's network.
    Private,
    /// Another variable reaches the same database through a better route.
    Duplicate,
    /// Recognised as a database but not something dbunk can open.
    Unsupported,
}

struct Pending {
    settings: Form,
    password: String,
    sentinel_password: String,
}

pub struct Candidate {
    pub variable: String,
    /// Path relative to the scanned folder.
    pub file: String,
    /// `DatabaseEngine` spelling; empty when the URL could not be read.
    pub engine: &'static str,
    pub provider: Option<Provider>,
    /// `host:port/database`, or empty. Never credentials.
    pub endpoint: String,
    pub name: String,
    pub environment: DevelopmentEnvironment,
    pub status: Status,
    pub note: Option<String>,
    pending: Option<Pending>,
}

/// One candidate ready for `save_engine_with_credentials`.
pub struct Connection {
    pub settings: Form,
    pub password: String,
    pub secondary_password: String,
}

pub struct Report {
    pub folder: String,
    pub files: usize,
    pub candidates: Vec<Candidate>,
    /// A limit stopped the scan before every file or variable was read.
    pub truncated: bool,
}

impl Candidate {
    pub fn selectable(&self) -> bool {
        self.pending.is_some()
    }

    pub fn connection(
        &self,
        environment: DevelopmentEnvironment,
        read_only: bool,
    ) -> Option<Connection> {
        let pending = self.pending.as_ref()?;
        let mut settings = pending.settings.clone();
        stamp(&mut settings, &self.name, environment, read_only);
        Some(Connection {
            settings,
            password: pending.password.clone(),
            secondary_password: pending.sentinel_password.clone(),
        })
    }
}

fn stamp(form: &mut Form, name: &str, environment: DevelopmentEnvironment, read_only: bool) {
    macro_rules! set {
        ($c:expr) => {{
            $c.name = name.to_owned();
            $c.environment = environment;
            $c.safe_mode = DevelopmentSafeMode::Protected;
            $c.read_only |= read_only;
        }};
    }
    match form {
        Form::PostgreSQL(c) => set!(c),
        Form::MySQL(c) => set!(c),
        Form::SQLite(c) => set!(c),
        Form::ClickHouse(c) => set!(c),
        Form::Redis(c) => set!(c),
        Form::SqlServer(c) | Form::Cassandra(c) => set!(c),
    }
}

/// `.env.production` is Production, `.env.staging` and `.env.preview` are
/// Staging, `.env.test` is Test. Everything else is Development.
pub fn environment_of(file_name: &str) -> DevelopmentEnvironment {
    let name = file_name.to_ascii_lowercase();
    if name.contains("prod") {
        DevelopmentEnvironment::Production
    } else if name.contains("stag") || name.contains("preview") {
        DevelopmentEnvironment::Staging
    } else if name.contains("test") {
        DevelopmentEnvironment::Test
    } else {
        DevelopmentEnvironment::Development
    }
}

fn env_file(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.starts_with(".env")
        && ![".example", ".sample", ".template", ".dist", ".defaults"]
            .iter()
            .any(|suffix| lower.ends_with(suffix))
}

/// `KEY=value` pairs of one dotenv file. Quotes are removed, an unquoted
/// trailing comment is dropped and nothing is expanded.
fn assignments(text: &str) -> Vec<(&str, &str)> {
    let mut found = Vec::new();
    for line in text.lines().take(MAX_LINES) {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").map_or(line, str::trim_start);
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim_end();
        if key.is_empty()
            || key.len() > 128
            || key.as_bytes()[0].is_ascii_digit()
            || !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            continue;
        }
        let value = value.trim();
        let value = match value.chars().next() {
            Some(quote @ ('"' | '\'' | '`')) => match value[1..].find(quote) {
                Some(end) => &value[1..=end],
                None => continue,
            },
            _ => value
                .split_once(" #")
                .map_or(value, |(head, _)| head.trim_end()),
        };
        found.push((key, value));
    }
    found
}

fn from_uri(uri: ParsedPostgresUri) -> (DevelopmentPostgresConnection, String, bool) {
    let defaulted = uri.tls_mode.is_none();
    let connection = DevelopmentPostgresConnection {
        name: String::new(),
        host: uri.host,
        port: uri.port,
        database: uri.database,
        user: uri.user,
        environment: DevelopmentEnvironment::Development,
        safe_mode: DevelopmentSafeMode::Protected,
        read_only: false,
        tls: DevelopmentTlsOptions {
            mode: uri.tls_mode.unwrap_or(DevelopmentTlsMode::Prefer),
            server_name: uri.server_name,
            ..Default::default()
        },
        driver_options: DevelopmentDriverOptions {
            alternate_hosts: uri.alternate_hosts,
            channel_binding: uri.channel_binding,
            ssl_negotiation: uri.ssl_negotiation,
            ssl_min_protocol_version: uri.ssl_min_protocol_version,
            ssl_max_protocol_version: uri.ssl_max_protocol_version,
            target_session_attrs: uri.target_session_attrs,
            load_balance_hosts: uri.load_balance_hosts,
            application_name: uri.application_name,
            connect_timeout_ms: uri.connect_timeout_ms,
            keepalive_seconds: uri.keepalive_seconds,
            keepalives: uri.keepalives,
            keepalive_interval_seconds: uri.keepalive_interval_seconds,
            keepalive_count: uri.keepalive_count,
            ..Default::default()
        },
        ssh_tunnel: None,
    };
    (connection, uri.password.unwrap_or_default(), defaulted)
}

fn from_settings(parsed: ParsedPostgresService) -> (DevelopmentPostgresConnection, String, bool) {
    let mut options = parsed.driver_options;
    // A value in a project file is not consent to read a local password
    // file or to use a system Kerberos ticket.
    options.passfile = None;
    options.kerberos_service = None;
    options.gss_encryption = false;
    let mut tls = parsed.tls;
    // Nor to read key material from wherever the file points.
    tls.root_cert_path = None;
    tls.client_cert_path = None;
    tls.client_key_path = None;
    let connection = DevelopmentPostgresConnection {
        name: String::new(),
        host: parsed.host,
        port: parsed.port,
        database: parsed.database,
        user: parsed.user,
        environment: DevelopmentEnvironment::Development,
        safe_mode: DevelopmentSafeMode::Protected,
        read_only: parsed.read_only,
        tls,
        driver_options: options,
        ssh_tunnel: None,
    };
    (
        connection,
        parsed.password.unwrap_or_default(),
        parsed.tls_defaulted,
    )
}

enum Parsed {
    Ignore,
    Unsupported(Option<Provider>, String),
    Found(Box<Pending>, bool),
}

fn read(value: &str) -> Parsed {
    let Some(scheme) = provider::scheme(value) else {
        return Parsed::Ignore;
    };
    if !provider::is_database(&scheme) {
        return Parsed::Ignore;
    }
    if let Some(reason) = provider::unsupported(&scheme) {
        let provider = scheme.starts_with("prisma").then_some(Provider::Prisma);
        return Parsed::Unsupported(provider, reason.into());
    }
    if value.contains('$') {
        return Parsed::Unsupported(
            None,
            "Built from other variables. Paste the resolved URL into a new connection".into(),
        );
    }
    if provider::is_postgres(&scheme) {
        let (connection, password, defaulted) = match parse_postgres_connection(value) {
            Ok(PostgresImport::Uri(uri)) => from_uri(*uri),
            Ok(PostgresImport::Settings(parsed)) => from_settings(*parsed),
            Ok(PostgresImport::Service(_)) => {
                return Parsed::Unsupported(None, "Refers to a pg_service.conf entry".into())
            }
            Err(error) => return Parsed::Unsupported(None, error),
        };
        return Parsed::Found(
            Box::new(Pending {
                settings: Form::PostgreSQL(connection),
                password,
                sentinel_password: String::new(),
            }),
            defaulted,
        );
    }
    match connection_string::parse(value) {
        Ok(imported) => Parsed::Found(
            Box::new(Pending {
                settings: imported.settings,
                password: imported.password,
                sentinel_password: imported.sentinel_password,
            }),
            false,
        ),
        Err(error) => Parsed::Unsupported(None, error),
    }
}

struct Draft {
    candidate: Candidate,
    recognition: Option<Recognition>,
    /// Engine, canonical host, database and login of the database reached.
    identity: Option<String>,
}

fn draft(folder: &str, file: &str, variable: &str, value: &str) -> Option<Draft> {
    let file_name = file.rsplit('/').next().unwrap_or(file);
    let mut candidate = Candidate {
        variable: variable.to_owned(),
        file: file.to_owned(),
        engine: "",
        provider: None,
        endpoint: String::new(),
        name: String::new(),
        environment: environment_of(file_name),
        status: Status::Unsupported,
        note: None,
        pending: None,
    };
    let (mut pending, tls_defaulted) = match read(value) {
        Parsed::Ignore => return None,
        Parsed::Unsupported(provider, reason) => {
            candidate.provider = provider;
            candidate.note = Some(reason);
            return Some(Draft {
                candidate,
                recognition: None,
                identity: None,
            });
        }
        Parsed::Found(pending, defaulted) => (pending, defaulted),
    };
    let endpoint = pending.settings.endpoint();
    let recognition =
        provider::recognize(&endpoint.host, endpoint.port.unwrap_or(0), &endpoint.user);
    if let (Form::PostgreSQL(connection), Some(recognized)) = (&mut pending.settings, &recognition)
    {
        if tls_defaulted && recognized.route != Route::Private {
            connection.tls.mode = recognized.default_tls(&endpoint.host);
        }
    }
    candidate.engine = pending.settings.engine();
    candidate.provider = recognition.as_ref().map(|r| r.provider);
    candidate.endpoint = endpoint.label();
    candidate.name = format!(
        "{folder} {}",
        candidate.provider.map_or(candidate.engine, Provider::name)
    );
    candidate.status = match recognition.as_ref().map(|r| r.route) {
        Some(Route::Private) => Status::Private,
        _ => Status::Ready,
    };
    candidate.note = recognition.as_ref().and_then(Recognition::caution);
    let host = recognition.as_ref().map_or_else(
        || endpoint.label().to_ascii_lowercase(),
        |r| r.identity(&endpoint.host),
    );
    let login = match &recognition {
        Some(r) if r.project.is_some() => endpoint.user.split('.').next().unwrap_or_default(),
        _ => endpoint.user.as_str(),
    };
    let identity = format!(
        "{}\n{host}\n{}\n{login}",
        candidate.engine, endpoint.database
    );
    candidate.pending = Some(*pending);
    Some(Draft {
        candidate,
        recognition,
        identity: Some(identity),
    })
}

/// Move the winner of a duplicate group off a transaction pooler when the
/// provider has an exact session endpoint for the same database.
fn settle(draft: &mut Draft) {
    let (Some(recognized), Some(pending)) = (&draft.recognition, &mut draft.candidate.pending)
    else {
        return;
    };
    let Form::PostgreSQL(connection) = &mut pending.settings else {
        return;
    };
    if let Some((host, port)) = recognized.session_endpoint(&connection.host, connection.port) {
        connection.host = host;
        connection.port = port;
        draft.candidate.endpoint = pending.settings.endpoint().label();
        draft.candidate.note = Some(format!(
            "The file points at {}'s transaction pooler. dbunk uses the session endpoint for the same database",
            recognized.provider.name()
        ));
    }
}

/// The scan itself, over file contents already read. `sources` pairs a
/// path relative to the folder with that file's text.
pub fn scan_sources(folder: &str, sources: &[(String, String)]) -> Report {
    let mut drafts: Vec<Draft> = Vec::new();
    let mut truncated = false;
    'files: for (file, text) in sources {
        for (variable, value) in assignments(text) {
            if drafts.len() >= MAX_CANDIDATES {
                truncated = true;
                break 'files;
            }
            if let Some(draft) = draft(folder, file, variable, value) {
                drafts.push(draft);
            }
        }
    }
    // Keep the best route to each database; the rest become duplicates.
    let mut best: HashMap<String, usize> = HashMap::new();
    for (index, draft) in drafts.iter().enumerate() {
        let Some(identity) = &draft.identity else {
            continue;
        };
        let rank = |d: &Draft| d.recognition.as_ref().map_or(0, Recognition::preference);
        match best.get(identity) {
            Some(&current) if rank(&drafts[current]) <= rank(draft) => {}
            _ => {
                best.insert(identity.clone(), index);
            }
        }
    }
    for index in 0..drafts.len() {
        let Some(winner) = drafts[index]
            .identity
            .as_ref()
            .and_then(|identity| best.get(identity).copied())
        else {
            continue;
        };
        if winner == index {
            settle(&mut drafts[index]);
            continue;
        }
        let (variable, file) = {
            let kept = &drafts[winner].candidate;
            (kept.variable.clone(), kept.file.clone())
        };
        let candidate = &mut drafts[index].candidate;
        candidate.status = Status::Duplicate;
        candidate.pending = None;
        candidate.note = Some(if file == candidate.file {
            format!("Same database as {variable}")
        } else {
            format!("Same database as {variable} in {file}")
        });
    }
    let mut candidates: Vec<Candidate> = drafts.into_iter().map(|d| d.candidate).collect();
    // Two databases at one provider need telling apart in the sidebar.
    let mut counts: HashMap<String, usize> = HashMap::new();
    for candidate in candidates.iter().filter(|c| c.selectable()) {
        *counts.entry(candidate.name.clone()).or_default() += 1;
    }
    for candidate in candidates.iter_mut().filter(|c| c.selectable()) {
        if counts[&candidate.name] > 1 {
            candidate.name = format!("{} ({})", candidate.name, candidate.variable);
        }
    }
    Report {
        folder: folder.to_owned(),
        files: sources.len(),
        candidates,
        truncated,
    }
}

fn env_files(folder: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(folder) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries
        .flatten()
        .filter(|entry| entry.file_name().to_str().is_some_and(env_file))
        .map(|entry| entry.path())
        .collect();
    files.sort();
    files.truncate(MAX_FILES_PER_FOLDER);
    files
}

fn workspaces(parent: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(parent) else {
        return Vec::new();
    };
    let mut folders: Vec<PathBuf> = entries
        .flatten()
        // `file_type` does not follow links.
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .map(|entry| entry.path())
        .collect();
    folders.sort();
    folders.truncate(MAX_WORKSPACES);
    folders
}

fn read_bounded(path: &Path) -> Option<String> {
    let metadata = fs::symlink_metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() > MAX_FILE_BYTES {
        return None;
    }
    let mut text = String::new();
    fs::File::open(path)
        .ok()?
        .take(MAX_FILE_BYTES + 1)
        .read_to_string(&mut text)
        .ok()?;
    (text.len() as u64 <= MAX_FILE_BYTES).then_some(text)
}

/// Scan `root`, its `prisma` folder and each package directly under `apps`
/// and `packages`. Blocking: call from a worker thread.
pub fn scan(root: &Path) -> Result<Report, String> {
    if !fs::symlink_metadata(root).is_ok_and(|metadata| metadata.is_dir()) {
        return Err("Choose a project folder".into());
    }
    let folder = root
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty() && name.len() <= 64)
        .unwrap_or("Project")
        .to_owned();
    let mut folders = vec![root.to_path_buf(), root.join("prisma")];
    for group in ["apps", "packages"] {
        folders.extend(workspaces(&root.join(group)));
    }
    let mut sources = Vec::new();
    let mut truncated = false;
    'folders: for folder in &folders {
        for path in env_files(folder) {
            if sources.len() >= MAX_FILES {
                truncated = true;
                break 'folders;
            }
            let Some(text) = read_bounded(&path) else {
                continue;
            };
            let relative = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            sources.push((relative, text));
        }
    }
    let mut report = scan_sources(&folder, &sources);
    report.truncated |= truncated;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NEON: &str = "ep-cool-darkness-123456.us-east-2.aws.neon.tech";
    const NEON_POOLED: &str = "ep-cool-darkness-123456-pooler.us-east-2.aws.neon.tech";
    const SUPABASE: &str = "aws-0-ap-south-1.pooler.supabase.com";

    fn report(sources: &[(&str, String)]) -> Report {
        let sources: Vec<_> = sources
            .iter()
            .map(|(file, text)| ((*file).to_owned(), text.clone()))
            .collect();
        scan_sources("acme-web", &sources)
    }

    fn postgres(candidate: &Candidate) -> DevelopmentPostgresConnection {
        match candidate
            .connection(candidate.environment, false)
            .unwrap()
            .settings
        {
            Form::PostgreSQL(connection) => connection,
            _ => panic!("expected PostgreSQL"),
        }
    }

    #[test]
    fn a_vercel_env_file_yields_one_neon_and_one_upstash_connection() {
        let text = format!(
            "# Created by Vercel CLI\n\
             DATABASE_URL=\"postgres://neondb_owner:s3cret@{NEON_POOLED}/neondb?sslmode=require\"\n\
             DATABASE_URL_UNPOOLED=\"postgresql://neondb_owner:s3cret@{NEON}/neondb?sslmode=require\"\n\
             POSTGRES_PRISMA_URL=\"postgres://neondb_owner:s3cret@{NEON_POOLED}/neondb?connect_timeout=15&sslmode=require\"\n\
             KV_URL=\"rediss://default:t0ken@eu1-fit-cat-30000.upstash.io:6379\"\n\
             KV_REST_API_URL=\"https://eu1-fit-cat-30000.upstash.io\"\n\
             NEXT_PUBLIC_SITE=https://acme.example\n"
        );
        let report = report(&[(".env.local", text)]);
        let summary: Vec<_> = report
            .candidates
            .iter()
            .map(|c| (c.variable.as_str(), c.status, c.provider))
            .collect();
        assert_eq!(
            summary,
            [
                ("DATABASE_URL", Status::Duplicate, Some(Provider::Neon)),
                ("DATABASE_URL_UNPOOLED", Status::Ready, Some(Provider::Neon)),
                (
                    "POSTGRES_PRISMA_URL",
                    Status::Duplicate,
                    Some(Provider::Neon)
                ),
                ("KV_URL", Status::Ready, Some(Provider::Upstash)),
            ]
        );
        let pooled = &report.candidates[0];
        assert!(!pooled.selectable() && pooled.connection(pooled.environment, false).is_none());
        assert_eq!(
            pooled.note.as_deref(),
            Some("Same database as DATABASE_URL_UNPOOLED")
        );
        let direct = &report.candidates[1];
        assert_eq!(direct.name, "acme-web Neon");
        assert_eq!(direct.endpoint, format!("{NEON}:5432/neondb"));
        assert_eq!(direct.environment, DevelopmentEnvironment::Development);
        let saved = direct.connection(direct.environment, false).unwrap();
        assert_eq!(saved.password, "s3cret");
        assert_eq!(saved.settings.name(), "acme-web Neon");
        let redis = report.candidates[3]
            .connection(DevelopmentEnvironment::Development, false)
            .unwrap();
        assert_eq!(redis.password, "t0ken");
        assert!(matches!(redis.settings, Form::Redis(ref c) if c.use_tls && c.port == 6379));
    }

    #[test]
    fn a_lone_pooled_url_is_moved_to_its_session_endpoint() {
        let neon = report(&[(
            ".env",
            format!("DATABASE_URL=postgres://u:p@{NEON_POOLED}/neondb\n"),
        )]);
        let candidate = &neon.candidates[0];
        assert_eq!(candidate.status, Status::Ready);
        let connection = postgres(candidate);
        assert_eq!((connection.host.as_str(), connection.port), (NEON, 5432));
        // No sslmode in the file: Neon's certificate is publicly trusted.
        assert_eq!(connection.tls.mode, DevelopmentTlsMode::VerifyFull);
        assert!(candidate
            .note
            .as_ref()
            .unwrap()
            .contains("session endpoint"));

        let supabase = report(&[(
            ".env",
            format!("DATABASE_URL=postgresql://postgres.abcdefghijklmnopqrst:p@{SUPABASE}:6543/postgres\n"),
        )]);
        let candidate = &supabase.candidates[0];
        let connection = postgres(candidate);
        assert_eq!(
            (connection.host.as_str(), connection.port),
            (SUPABASE, 5432)
        );
        assert_eq!(connection.user, "postgres.abcdefghijklmnopqrst");
        // The pooler's root certificate is bundled.
        assert_eq!(connection.tls.mode, DevelopmentTlsMode::VerifyFull);
        assert_eq!(candidate.endpoint, format!("{SUPABASE}:5432/postgres"));
    }

    #[test]
    fn supabase_prefers_the_session_pooler_over_the_ipv6_direct_address() {
        let text = format!(
            "DIRECT_URL=postgresql://postgres:p@db.abcdefghijklmnopqrst.supabase.co:5432/postgres\n\
             DATABASE_URL=postgresql://postgres.abcdefghijklmnopqrst:p@{SUPABASE}:5432/postgres\n"
        );
        let report = report(&[(".env.production", text)]);
        assert_eq!(report.candidates[0].status, Status::Duplicate);
        let kept = &report.candidates[1];
        assert_eq!(kept.status, Status::Ready);
        assert_eq!(kept.environment, DevelopmentEnvironment::Production);
        assert!(postgres(kept).tls.mode == DevelopmentTlsMode::VerifyFull);
        // The caller decides read-only; the candidate never weakens it.
        assert!(matches!(
            kept.connection(kept.environment, true).unwrap().settings,
            Form::PostgreSQL(ref c) if c.read_only
        ));
    }

    #[test]
    fn explicit_tls_is_kept_and_the_same_database_in_two_files_is_listed_once() {
        let url = format!("postgres://u:p@{NEON}/neondb?sslmode=require");
        let report = report(&[
            (".env", format!("DATABASE_URL={url}\n")),
            (
                ".env.local",
                format!("DATABASE_URL={url}\nOTHER=postgres://u:p@{NEON}/analytics\n"),
            ),
        ]);
        let statuses: Vec<_> = report.candidates.iter().map(|c| c.status).collect();
        assert_eq!(statuses, [Status::Ready, Status::Duplicate, Status::Ready]);
        assert_eq!(
            postgres(&report.candidates[0]).tls.mode,
            DevelopmentTlsMode::Require
        );
        assert_eq!(
            report.candidates[1].note.as_deref(),
            Some("Same database as DATABASE_URL in .env")
        );
        // Two databases at one provider get distinct names.
        assert_eq!(report.candidates[0].name, "acme-web Neon (DATABASE_URL)");
        assert_eq!(report.candidates[2].name, "acme-web Neon (OTHER)");
    }

    #[test]
    fn dead_ends_are_listed_without_echoing_their_values() {
        let text = "DATABASE_URL=\"prisma+postgres://accelerate.prisma-data.net/?api_key=SECRETKEY\"\n\
                    TURSO_DATABASE_URL=libsql://acme-db.turso.io\n\
                    BUILT=postgres://${PGUSER}:${PGPASSWORD}@db.example/app\n\
                    INTERNAL=postgresql://postgres:s3cr3tpw@postgres.railway.internal:5432/railway\n\
                    BROKEN=postgres://u:p@db.example/app?sslrootcert=/etc/ca.pem&bogus_ssl_option=1\n";
        let report = report(&[("prisma/.env", text.into())]);
        let [prisma, turso, built, internal, broken] = &report.candidates[..] else {
            panic!("expected five candidates");
        };
        assert_eq!(prisma.status, Status::Unsupported);
        assert_eq!(prisma.provider, Some(Provider::Prisma));
        assert!(prisma.note.as_ref().unwrap().contains("Accelerate"));
        assert_eq!(turso.status, Status::Unsupported);
        assert_eq!(built.status, Status::Unsupported);
        assert!(built.note.as_ref().unwrap().contains("other variables"));
        assert_eq!(internal.status, Status::Private);
        assert!(internal.selectable());
        assert_eq!(postgres(internal).tls.mode, DevelopmentTlsMode::Prefer);
        assert_eq!(broken.status, Status::Unsupported);
        for candidate in &report.candidates {
            let shown = format!(
                "{} {} {}",
                candidate.name,
                candidate.endpoint,
                candidate.note.as_deref().unwrap_or_default()
            );
            for secret in ["SECRETKEY", "s3cr3tpw", "PGPASSWORD"] {
                assert!(!shown.contains(secret), "{shown}");
            }
            if candidate.status == Status::Unsupported {
                assert!(candidate.endpoint.is_empty() && !candidate.selectable());
            }
        }
    }

    #[test]
    fn dotenv_lines_parse_conservatively() {
        let text = "\n# comment\nexport A=\"one\" # trailing\nB = two # note\nC='thr#ee'\n\
                    9BAD=x\nNO_EQUALS\nD=\"unterminated\nE=\n bad key=x\n";
        assert_eq!(
            assignments(text),
            [("A", "one"), ("B", "two"), ("C", "thr#ee"), ("E", "")]
        );
        for (file, environment) in [
            (".env", DevelopmentEnvironment::Development),
            (".env.local", DevelopmentEnvironment::Development),
            (".env.production.local", DevelopmentEnvironment::Production),
            (".env.staging", DevelopmentEnvironment::Staging),
            (".env.preview", DevelopmentEnvironment::Staging),
            (".env.test", DevelopmentEnvironment::Test),
        ] {
            assert_eq!(environment_of(file), environment, "{file}");
        }
        assert!(env_file(".env") && env_file(".env.local") && env_file(".ENV.production"));
        assert!(!env_file(".env.example") && !env_file("env") && !env_file(".envrc.sample"));
    }

    #[test]
    fn the_candidate_limit_is_reported() {
        let text: String = (0..MAX_CANDIDATES + 5)
            .map(|i| format!("DB_{i}=postgres://u:p@db{i}.example/app\n"))
            .collect();
        let report = report(&[(".env", text)]);
        assert_eq!(report.candidates.len(), MAX_CANDIDATES);
        assert!(report.truncated);
    }

    #[test]
    fn folders_are_read_without_following_links_or_reading_examples() {
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("acme-web");
        fs::create_dir_all(project.join("prisma")).unwrap();
        fs::create_dir_all(project.join("apps/api")).unwrap();
        fs::create_dir_all(project.join("node_modules/pkg")).unwrap();
        let url = |db: &str| format!("DATABASE_URL=postgres://u:p@db.example/{db}\n");
        fs::write(project.join(".env"), url("root")).unwrap();
        fs::write(project.join(".env.example"), url("example")).unwrap();
        fs::write(project.join("prisma/.env"), url("prisma")).unwrap();
        fs::write(project.join("apps/api/.env.local"), url("api")).unwrap();
        fs::write(project.join("node_modules/pkg/.env"), url("dependency")).unwrap();
        fs::write(project.join(".env.huge"), "X=1\n".repeat(100_000)).unwrap();
        let outside = root.path().join("outside.env");
        fs::write(&outside, url("outside")).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, project.join(".env.linked")).unwrap();

        let report = scan(&project).unwrap();
        let found: Vec<_> = report
            .candidates
            .iter()
            .map(|c| (c.file.as_str(), c.endpoint.as_str()))
            .collect();
        assert_eq!(
            found,
            [
                (".env", "db.example:5432/root"),
                ("prisma/.env", "db.example:5432/prisma"),
                ("apps/api/.env.local", "db.example:5432/api"),
            ]
        );
        assert_eq!((report.folder.as_str(), report.files), ("acme-web", 3));
        assert!(!report.truncated);
        assert!(scan(&project.join(".env")).is_err());
        assert!(scan(&project.join("missing")).is_err());
    }
}
