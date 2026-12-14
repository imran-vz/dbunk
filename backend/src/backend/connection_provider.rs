//! Recognise a hosted database provider from an endpoint. Offline and pure:
//! nothing here opens a socket, reads a file or signs in. Recognition only
//! tunes an import the user started, and every tuned field stays editable.
use super::DevelopmentTlsMode;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Provider {
    Supabase,
    Neon,
    Prisma,
    Vercel,
    Fly,
    Railway,
    Render,
    PlanetScale,
    Upstash,
    RedisCloud,
    ClickHouseCloud,
    Aws,
    Azure,
    DigitalOcean,
    Timescale,
    Cockroach,
    Astra,
    Aiven,
    TiDb,
    CrunchyBridge,
}

/// How an endpoint reaches the database. A SQL client needs a session: its
/// settings, prepared statements and locks must survive between statements.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    Direct,
    SessionPooler,
    /// Each transaction may land on a different server connection.
    TransactionPooler,
    /// Resolves only inside the provider's private network.
    Private,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Recognition {
    pub provider: Provider,
    pub route: Route,
    /// The provider's own project reference, when the endpoint carries one.
    pub project: Option<String>,
}

/// Domain suffixes, matched on a label boundary. Longer suffixes of the same
/// provider need no entry of their own.
const SUFFIXES: &[(&str, Provider)] = &[
    ("supabase.co", Provider::Supabase),
    ("supabase.com", Provider::Supabase),
    ("neon.tech", Provider::Neon),
    ("prisma.io", Provider::Prisma),
    ("prisma-data.net", Provider::Prisma),
    ("vercel-storage.com", Provider::Vercel),
    ("fly.dev", Provider::Fly),
    ("flycast", Provider::Fly),
    ("flympg.net", Provider::Fly),
    ("rlwy.net", Provider::Railway),
    ("railway.internal", Provider::Railway),
    ("render.com", Provider::Render),
    ("psdb.cloud", Provider::PlanetScale),
    ("upstash.io", Provider::Upstash),
    ("redis-cloud.com", Provider::RedisCloud),
    ("redislabs.com", Provider::RedisCloud),
    ("clickhouse.cloud", Provider::ClickHouseCloud),
    ("rds.amazonaws.com", Provider::Aws),
    ("rds.amazonaws.com.cn", Provider::Aws),
    ("cache.amazonaws.com", Provider::Aws),
    ("database.windows.net", Provider::Azure),
    ("database.azure.com", Provider::Azure),
    ("cache.windows.net", Provider::Azure),
    ("db.ondigitalocean.com", Provider::DigitalOcean),
    ("timescale.com", Provider::Timescale),
    ("tigerdata.com", Provider::Timescale),
    ("cockroachlabs.cloud", Provider::Cockroach),
    ("astra.datastax.com", Provider::Astra),
    ("aivencloud.com", Provider::Aiven),
    ("tidbcloud.com", Provider::TiDb),
    ("postgresbridge.com", Provider::CrunchyBridge),
];

fn normal(host: &str) -> String {
    host.trim().trim_end_matches('.').to_ascii_lowercase()
}

/// Render's internal addresses are bare service IDs with no domain.
fn render_internal(host: &str) -> bool {
    !host.contains('.')
        && ["dpg-", "red-"].iter().any(|prefix| {
            host.strip_prefix(prefix).is_some_and(|rest| {
                rest.len() >= 8 && rest.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            })
        })
}

impl Provider {
    pub fn name(self) -> &'static str {
        match self {
            Self::Supabase => "Supabase",
            Self::Neon => "Neon",
            Self::Prisma => "Prisma Postgres",
            Self::Vercel => "Vercel",
            Self::Fly => "Fly.io",
            Self::Railway => "Railway",
            Self::Render => "Render",
            Self::PlanetScale => "PlanetScale",
            Self::Upstash => "Upstash",
            Self::RedisCloud => "Redis Cloud",
            Self::ClickHouseCloud => "ClickHouse Cloud",
            Self::Aws => "AWS",
            Self::Azure => "Azure",
            Self::DigitalOcean => "DigitalOcean",
            Self::Timescale => "Tiger Cloud",
            Self::Cockroach => "CockroachDB Cloud",
            Self::Astra => "DataStax Astra",
            Self::Aiven => "Aiven",
            Self::TiDb => "TiDB Cloud",
            Self::CrunchyBridge => "Crunchy Bridge",
        }
    }

    /// Stable lowercase identifier, used for asset names.
    pub fn slug(self) -> &'static str {
        match self {
            Self::Supabase => "supabase",
            Self::Neon => "neon",
            Self::Prisma => "prisma",
            Self::Vercel => "vercel",
            Self::Fly => "fly",
            Self::Railway => "railway",
            Self::Render => "render",
            Self::PlanetScale => "planetscale",
            Self::Upstash => "upstash",
            Self::RedisCloud => "redis-cloud",
            Self::ClickHouseCloud => "clickhouse-cloud",
            Self::Aws => "aws",
            Self::Azure => "azure",
            Self::DigitalOcean => "digitalocean",
            Self::Timescale => "timescale",
            Self::Cockroach => "cockroach",
            Self::Astra => "astra",
            Self::Aiven => "aiven",
            Self::TiDb => "tidb",
            Self::CrunchyBridge => "crunchy-bridge",
        }
    }

    pub fn of_host(host: &str) -> Option<Self> {
        let host = normal(host);
        if host.is_empty() || host.starts_with('/') {
            return None;
        }
        if render_internal(&host) {
            return Some(Self::Render);
        }
        SUFFIXES.iter().find_map(|(suffix, provider)| {
            host.strip_suffix(suffix)
                .is_some_and(|head| head.is_empty() || head.ends_with('.'))
                .then_some(*provider)
        })
    }

    /// TLS to use when a pasted string states no preference. Verification is
    /// claimed only where the provider serves a publicly trusted certificate;
    /// the others sign with their own authority and need its root file.
    pub fn default_tls(self) -> DevelopmentTlsMode {
        match self {
            Self::Neon
            | Self::PlanetScale
            | Self::Upstash
            | Self::ClickHouseCloud
            | Self::Azure => DevelopmentTlsMode::VerifyFull,
            _ => DevelopmentTlsMode::Require,
        }
    }
}

fn project_ref(value: &str) -> Option<String> {
    (!value.is_empty() && value.len() <= 64 && value.bytes().all(|b| b.is_ascii_alphanumeric()))
        .then(|| value.to_owned())
}

const PLANETSCALE_PGBOUNCER: u16 = 6432;

pub fn recognize(host: &str, port: u16, user: &str) -> Option<Recognition> {
    let provider = Provider::of_host(host)?;
    let host = normal(host);
    let first = host.split('.').next().unwrap_or_default();
    let (route, project) = match provider {
        Provider::Supabase if host.ends_with(".pooler.supabase.com") => (
            if port == 6543 {
                Route::TransactionPooler
            } else {
                Route::SessionPooler
            },
            user.split_once('.').and_then(|(_, tail)| project_ref(tail)),
        ),
        Provider::Supabase => (
            if port == 6543 {
                Route::TransactionPooler
            } else {
                Route::Direct
            },
            host.strip_prefix("db.")
                .and_then(|rest| rest.split('.').next())
                .and_then(project_ref),
        ),
        Provider::Neon if first.ends_with("-pooler") => (Route::TransactionPooler, None),
        // PlanetScale Postgres serves PgBouncer on 6432 beside the direct
        // port on the same host.
        Provider::PlanetScale if port == PLANETSCALE_PGBOUNCER => (Route::TransactionPooler, None),
        Provider::Fly if host.ends_with(".flycast") => (Route::Private, None),
        Provider::Railway if host.ends_with(".railway.internal") => (Route::Private, None),
        Provider::Render if !host.contains('.') => (Route::Private, None),
        _ => (Route::Direct, None),
    };
    Some(Recognition {
        provider,
        route,
        project,
    })
}

impl Recognition {
    /// The same database through a route that keeps a session. Offered only
    /// where the rewrite is exact and reaches the same networks: Supabase's
    /// shared pooler serves sessions on 5432, and a Neon endpoint drops its
    /// `-pooler` suffix. Supabase's dedicated pooler is left alone, because
    /// its direct port is reachable over IPv6 only.
    /// The TLS mode import fills in when the string names none. Providers
    /// that sign with their own authority get Verify full only where their
    /// root certificate ships with dbunk and the route was checked.
    pub fn default_tls(&self, host: &str) -> DevelopmentTlsMode {
        let bundled = crate::postgres::tls::bundled::for_name(host).is_some();
        match self.provider {
            Provider::Supabase if bundled && normal(host).ends_with(".pooler.supabase.com") => {
                DevelopmentTlsMode::VerifyFull
            }
            Provider::Aws if bundled => DevelopmentTlsMode::VerifyFull,
            provider => provider.default_tls(),
        }
    }

    pub fn session_endpoint(&self, host: &str, port: u16) -> Option<(String, u16)> {
        if self.route != Route::TransactionPooler {
            return None;
        }
        let host = normal(host);
        match self.provider {
            Provider::Supabase if host.ends_with(".pooler.supabase.com") => Some((host, 5432)),
            Provider::PlanetScale => Some((host, 5432)),
            Provider::Neon => {
                let (first, rest) = host.split_once('.')?;
                Some((format!("{}.{rest}", first.strip_suffix("-pooler")?), port))
            }
            _ => None,
        }
    }

    /// One identity for every route to the same database, so a pooled and a
    /// direct URL in one project are recognised as duplicates.
    pub fn identity(&self, host: &str) -> String {
        let host = normal(host);
        match (self.provider, &self.project) {
            (Provider::Supabase, Some(project)) => format!("supabase:{project}"),
            (Provider::Neon, _) => host.split_once('.').map_or(host.clone(), |(first, rest)| {
                format!("{}.{rest}", first.trim_end_matches("-pooler"))
            }),
            _ => host,
        }
    }

    /// Lower is better when several routes reach one database. Supabase's
    /// session pooler wins over its direct address, which needs IPv6.
    pub fn preference(&self) -> u8 {
        match (self.provider, self.route) {
            (Provider::Supabase, Route::SessionPooler) => 0,
            (Provider::Supabase, Route::Direct) => 2,
            (_, Route::Direct) => 0,
            (_, Route::SessionPooler | Route::TransactionPooler) => 1,
            (_, Route::Private) => 3,
        }
    }

    /// What the user should know about this route, if anything.
    pub fn caution(&self) -> Option<String> {
        let name = self.provider.name();
        match self.route {
            Route::TransactionPooler => Some(format!(
                "This is {name}'s transaction pooler. Session settings, prepared statements and locks do not survive between statements"
            )),
            Route::Private => Some(format!(
                "This address resolves only inside {name}'s private network"
            )),
            _ => None,
        }
    }
}

/// The connection string inside one pasted `.env` line: `export` prefix,
/// variable name and surrounding quotes removed. Text that is not a single
/// assignment of a URL comes back unchanged, so ADO.NET strings such as
/// `Server=db;Password=…` are never cut.
pub fn unwrap_assignment(text: &str) -> &str {
    let line = text.trim();
    if line.contains(['\n', '\r']) {
        return text;
    }
    let body = line.strip_prefix("export ").map_or(line, str::trim_start);
    let Some((key, value)) = body.split_once('=') else {
        return text;
    };
    let key = key.trim_end();
    if key.is_empty()
        || key.as_bytes()[0].is_ascii_digit()
        || !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return text;
    }
    let value = unquote(value.trim());
    if scheme(value).is_some() {
        value
    } else {
        text
    }
}

pub(crate) fn unquote(value: &str) -> &str {
    for quote in ['"', '\'', '`'] {
        if let Some(inner) = value
            .strip_prefix(quote)
            .and_then(|rest| rest.strip_suffix(quote))
        {
            return inner;
        }
    }
    value
}

/// Lowercase URL scheme, with a `jdbc:` prefix kept. None for anything that
/// does not start with one.
pub fn scheme(value: &str) -> Option<String> {
    let (head, _) = value.split_once("://")?;
    let head = head.to_ascii_lowercase();
    (!head.is_empty()
        && head.as_bytes()[0].is_ascii_lowercase()
        && head
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"+.-:".contains(&b)))
    .then_some(head)
}

pub fn is_postgres(scheme: &str) -> bool {
    matches!(scheme, "postgres" | "postgresql" | "jdbc:postgresql")
}

/// Database URLs dbunk recognises but cannot open, with what to do instead.
pub fn unsupported(scheme: &str) -> Option<&'static str> {
    match scheme {
        "prisma" | "prisma+postgres" => Some(
            "This is a Prisma Accelerate URL. It carries an API key, not a database address. Copy the direct TCP connection string from the Prisma Console",
        ),
        "libsql" => Some("Turso and libSQL databases are not supported yet"),
        "mongodb" | "mongodb+srv" => Some("MongoDB is not supported"),
        _ => None,
    }
}

/// Whether a `.env` value is worth listing as a database. Web, queue and
/// storage URLs are ignored without comment.
pub fn is_database(scheme: &str) -> bool {
    let base = scheme.strip_prefix("jdbc:").unwrap_or(scheme);
    let base = base.split(['+', ':']).next().unwrap_or(base);
    unsupported(scheme).is_some()
        || matches!(
            base,
            "postgres"
                | "postgresql"
                | "mysql"
                | "mariadb"
                | "redis"
                | "rediss"
                | "clickhouse"
                | "clickhouses"
                | "ch"
                | "sqlserver"
                | "mssql"
                | "cassandra"
                | "cassandras"
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_roots_raise_the_default_only_where_they_apply() {
        let default = |host: &str, port| recognize(host, port, "u").unwrap().default_tls(host);
        for host in [
            "aws-0-ap-south-1.pooler.supabase.com",
            "mydb.c9akciq32.us-east-1.rds.amazonaws.com",
        ] {
            assert_eq!(
                default(host, 5432),
                DevelopmentTlsMode::VerifyFull,
                "{host}"
            );
        }
        // The direct Supabase host was not checked. GovCloud, other AWS
        // services and per-cluster authorities have no bundled root.
        for host in [
            "db.abcdefghijklmnopqrst.supabase.co",
            "mydb.c9akciq32.us-gov-west-1.rds.amazonaws.com",
            "cache.c9akciq32.use1.cache.amazonaws.com",
            "db-postgresql-nyc3-1.b.db.ondigitalocean.com",
        ] {
            assert_eq!(default(host, 5432), DevelopmentTlsMode::Require, "{host}");
        }
    }

    #[test]
    fn planetscale_postgres_pgbouncer_port_moves_to_the_direct_port() {
        let host = "abc123-useast1-1.horizon.psdb.cloud";
        let pooled = recognize(host, 6432, "app.branch").expect("PlanetScale host");
        assert_eq!(pooled.route, Route::TransactionPooler);
        assert_eq!(
            pooled.session_endpoint(host, 6432),
            Some((host.to_owned(), 5432))
        );
        let direct = recognize(host, 5432, "app.branch").expect("PlanetScale host");
        assert_eq!(direct.route, Route::Direct);
        assert_eq!(direct.session_endpoint(host, 5432), None);
        // MySQL hosts on the usual port stay direct.
        let mysql = recognize("aws.connect.psdb.cloud", 3306, "user").expect("PlanetScale host");
        assert_eq!(mysql.route, Route::Direct);
        assert_eq!(
            Provider::of_host("x1.tsdb.cloud.tigerdata.com"),
            Some(Provider::Timescale)
        );
    }

    #[test]
    fn hosts_match_on_label_boundaries_only() {
        for (host, provider) in [
            ("db.abcdefghijklmnopqrst.supabase.co", Provider::Supabase),
            ("aws-0-ap-south-1.pooler.supabase.com", Provider::Supabase),
            (
                "ep-cool-darkness-123456.us-east-2.aws.neon.tech",
                Provider::Neon,
            ),
            ("DB.Prisma.IO.", Provider::Prisma),
            ("acme.flycast", Provider::Fly),
            ("mainline.proxy.rlwy.net", Provider::Railway),
            ("dpg-cabc123def456-a", Provider::Render),
            (
                "dpg-cabc123def456-a.oregon-postgres.render.com",
                Provider::Render,
            ),
            ("aws.connect.psdb.cloud", Provider::PlanetScale),
            ("eu1-fit-cat-30000.upstash.io", Provider::Upstash),
            ("app.abc.us-east-1.rds.amazonaws.com", Provider::Aws),
            ("acme.database.windows.net", Provider::Azure),
            ("acme.postgres.database.azure.com", Provider::Azure),
        ] {
            assert_eq!(Provider::of_host(host), Some(provider), "{host}");
        }
        for host in [
            "",
            "localhost",
            "127.0.0.1",
            "notsupabase.co",
            "supabase.co.attacker.example",
            "neon.tech.example",
            "/var/run/postgresql",
            "dpg-short",
            "db.internal",
        ] {
            assert_eq!(Provider::of_host(host), None, "{host}");
        }
    }

    #[test]
    fn supabase_routes_and_project_come_from_port_host_and_user() {
        let shared = "aws-0-ap-south-1.pooler.supabase.com";
        let pooled = recognize(shared, 6543, "postgres.abcdefghijklmnopqrst").unwrap();
        assert_eq!(pooled.route, Route::TransactionPooler);
        assert_eq!(pooled.project.as_deref(), Some("abcdefghijklmnopqrst"));
        assert_eq!(
            pooled.session_endpoint(shared, 6543),
            Some((shared.to_owned(), 5432))
        );
        let session = recognize(shared, 5432, "postgres.abcdefghijklmnopqrst").unwrap();
        assert_eq!(session.route, Route::SessionPooler);
        assert_eq!(session.session_endpoint(shared, 5432), None);
        assert_eq!(session.caution(), None);

        let direct = "db.abcdefghijklmnopqrst.supabase.co";
        let recognized = recognize(direct, 5432, "postgres").unwrap();
        assert_eq!(recognized.route, Route::Direct);
        assert_eq!(recognized.identity(direct), session.identity(shared));
        // The dedicated pooler's direct port needs IPv6, so it is not swapped.
        let dedicated = recognize(direct, 6543, "postgres").unwrap();
        assert_eq!(dedicated.route, Route::TransactionPooler);
        assert_eq!(dedicated.session_endpoint(direct, 6543), None);
        assert!(session.preference() < recognized.preference());
        // A hostile user name never becomes a project reference.
        assert_eq!(
            recognize(shared, 5432, "postgres.a/b").unwrap().project,
            None
        );
    }

    #[test]
    fn neon_pooled_endpoint_maps_to_its_direct_twin() {
        let pooled = "ep-cool-darkness-123456-pooler.us-east-2.aws.neon.tech";
        let direct = "ep-cool-darkness-123456.us-east-2.aws.neon.tech";
        let recognized = recognize(pooled, 5432, "neondb_owner").unwrap();
        assert_eq!(recognized.route, Route::TransactionPooler);
        assert_eq!(
            recognized.session_endpoint(pooled, 5432),
            Some((direct.to_owned(), 5432))
        );
        let twin = recognize(direct, 5432, "neondb_owner").unwrap();
        assert_eq!(twin.route, Route::Direct);
        assert_eq!(recognized.identity(pooled), twin.identity(direct));
        assert!(twin.preference() < recognized.preference());
        assert_eq!(Provider::Neon.default_tls(), DevelopmentTlsMode::VerifyFull);
        assert_eq!(
            Provider::Supabase.default_tls(),
            DevelopmentTlsMode::Require
        );
    }

    #[test]
    fn private_addresses_are_flagged() {
        for host in [
            "acme-db.flycast",
            "postgres.railway.internal",
            "dpg-cabc123def456-a",
        ] {
            let recognized = recognize(host, 5432, "postgres").unwrap();
            assert_eq!(recognized.route, Route::Private, "{host}");
            assert!(recognized.caution().unwrap().contains("private network"));
        }
    }

    #[test]
    fn env_lines_unwrap_and_ado_strings_stay_whole() {
        for line in [
            "DATABASE_URL=postgres://u:p@h/db",
            "export DATABASE_URL=\"postgres://u:p@h/db\"",
            "  DATABASE_URL = 'postgres://u:p@h/db'  ",
        ] {
            assert_eq!(unwrap_assignment(line), "postgres://u:p@h/db", "{line}");
        }
        for text in [
            "postgres://u:p@h/db?application_name=a=b",
            "Server=db.example;Password=http://x",
            "Server=tcp:db.example,1433;Initial Catalog=orders",
            "host=db.example dbname=app",
            "A=postgres://one\nB=postgres://two",
            "1ST=postgres://u@h/db",
        ] {
            assert_eq!(unwrap_assignment(text), text);
        }
    }

    #[test]
    fn schemes_classify_databases_and_known_dead_ends() {
        assert_eq!(scheme("PostgreSQL://h/db").as_deref(), Some("postgresql"));
        assert_eq!(
            scheme("jdbc:postgresql://h/db").as_deref(),
            Some("jdbc:postgresql")
        );
        assert_eq!(scheme("Server=x;Password=a://b"), None);
        assert_eq!(scheme("no scheme"), None);
        assert!(is_postgres("jdbc:postgresql") && !is_postgres("mysql"));
        for known in [
            "postgres",
            "mysql",
            "rediss",
            "redis+sentinel",
            "rediss+cluster",
            "clickhouse+https",
            "jdbc:sqlserver",
            "jdbc:clickhouse:https",
            "prisma+postgres",
            "libsql",
            "mongodb+srv",
        ] {
            assert!(is_database(known), "{known}");
        }
        for other in ["http", "https", "amqp", "s3", "file", "kafka"] {
            assert!(!is_database(other), "{other}");
        }
        assert!(unsupported("prisma+postgres")
            .unwrap()
            .contains("Accelerate"));
        assert_eq!(unsupported("postgres"), None);
    }
}
