use super::*;
use crate::backend::{DevelopmentEnvironment, DevelopmentSafeMode, DevelopmentTlsOptions};

fn input() -> DevelopmentPostgresConnection {
    DevelopmentPostgresConnection {
        name: "Never encoded".into(),
        host: "db.internal".into(),
        port: 5433,
        user: "app_user".into(),
        database: "orders".into(),
        environment: DevelopmentEnvironment::Development,
        safe_mode: DevelopmentSafeMode::Protected,
        read_only: true,
        tls: DevelopmentTlsOptions {
            mode: DevelopmentTlsMode::Prefer,
            ..Default::default()
        },
        driver_options: Default::default(),
        ssh_tunnel: None,
    }
}

#[test]
fn baseline_postgres_defaults_password_and_component_encoding() {
    let built = build_postgres_uri(&input()).unwrap();
    assert_eq!(built.uri, "postgres://app_user@db.internal:5433/orders");
    assert_eq!(built.omissions, UriOmissions::default());
    let parsed = parse_postgres_uri(" postgresql://admin:s%40cret@10.0.0.1/app ").unwrap();
    assert_eq!(
        (&*parsed.host, parsed.port, &*parsed.user, &*parsed.database),
        ("10.0.0.1", 5432, "admin", "app")
    );
    assert_eq!(parsed.password.as_deref(), Some("s@cret"));
    assert_eq!(parsed.tls_mode, None);
    let parsed =
        parse_postgres_uri("POSTGRES://u%2Bname:p%2Bass+word@h/sales%20db%2Farchive").unwrap();
    assert_eq!(parsed.user, "u+name");
    assert_eq!(parsed.password.as_deref(), Some("p+ass+word"));
    assert_eq!(parsed.database, "sales db/archive");
    let mut connection = input();
    connection.user = "a !'()*~_-.+@:/?#%界".into();
    connection.database = "db/😀".into();
    assert_eq!(
        build_postgres_uri(&connection).unwrap().uri,
        "postgres://a%20!'()*~_-.%2B%40%3A%2F%3F%23%25%E7%95%8C@db.internal:5433/db%2F%F0%9F%98%80"
    );
    connection.user.clear();
    connection.database.clear();
    connection.host.clear();
    connection.port = 0;
    assert_eq!(
        build_postgres_uri(&connection).unwrap().uri,
        "postgres://localhost:5432"
    );
    for uri in ["postgres://u@h/db", "postgres://u:@h/db"] {
        assert!(parse_postgres_uri(uri).unwrap().password.is_none());
    }
}

#[test]
fn export_round_trips_exact_identifiers_hosts_and_raw_dot_database_names() {
    for host in [
        "DB.example",
        "127.0.0.1",
        "::1",
        "[2001:db8::1]",
        "münchen.example",
    ] {
        for name in ["", ".", "..", "a/b", "a?b#c", "name%20literal", "未処理😀"] {
            let mut connection = input();
            connection.host = host.into();
            connection.user = name.into();
            connection.database = name.into();
            let exported = build_postgres_uri(&connection).unwrap();
            let parsed = parse_postgres_uri(&exported.uri).unwrap();
            assert_eq!(parsed.user, name);
            assert_eq!(
                parsed.database, name,
                "raw database must not undergo URL dot-segment normalization"
            );
            assert_eq!(parsed.host, host.trim_matches(['[', ']']));
            assert_eq!(parsed.port, connection.port);
            assert!(parsed.password.is_none());
        }
    }
    assert_eq!(
        parse_postgres_uri("postgres://u@[::1]:5432/db")
            .unwrap()
            .host,
        "::1"
    );
}

#[test]
fn only_exact_sslmode_applies_and_ignored_keys_are_ordered_and_unique() {
    for (mode, name) in [
        (DevelopmentTlsMode::Disable, "disable"),
        (DevelopmentTlsMode::Allow, "allow"),
        (DevelopmentTlsMode::Prefer, "prefer"),
        (DevelopmentTlsMode::Require, "require"),
        (DevelopmentTlsMode::VerifyCa, "verify-ca"),
        (DevelopmentTlsMode::VerifyFull, "verify-full"),
    ] {
        let parsed =
            parse_postgres_uri(&format!("postgres://u@h/db?sslmode={name}&sslmode={name}"))
                .unwrap();
        assert_eq!(parsed.tls_mode, Some(mode));
        assert!(parsed.ignored_params.is_empty());
        let mut connection = input();
        connection.tls.mode = mode;
        let exported = build_postgres_uri(&connection).unwrap();
        if mode == DevelopmentTlsMode::Prefer {
            assert!(!exported.uri.contains('?'));
        } else {
            assert!(exported.uri.ends_with(&format!("?sslmode={name}")));
        }
    }
    let parsed = parse_postgres_uri("postgres://u@h/db?sslrootcert=/private/ca&sslcert=cert&sslkey=key&connect_timeout=5&sslrootcert=again&password=not-applied&search+path=secret").unwrap();
    assert_eq!(parsed.tls_mode, None);
    assert!(parsed.password.is_none());
    assert_eq!(
        parsed.ignored_params,
        [
            "sslrootcert",
            "sslcert",
            "sslkey",
            "password",
            "search path"
        ]
    );
    assert_eq!(parsed.connect_timeout_ms, Some(5000));
    for mode in ["ALLOW", "REQUIRE", "other", ""] {
        assert_eq!(
            parse_postgres_uri(&format!("postgres://u@h/db?sslmode={mode}")).unwrap_err(),
            UriError::UnsupportedTlsMode
        );
    }
    for modes in [
        "require&sslmode=disable",
        "require&sslmode=unknown",
        "unknown&sslmode=other",
    ] {
        assert_eq!(
            parse_postgres_uri(&format!("postgres://h/db?sslmode={modes}")).unwrap_err(),
            UriError::ConflictingTlsModes
        );
    }
}

#[test]
fn multi_host_and_binding_round_trip_without_credentials() {
    let mut saved = input();
    saved.driver_options.alternate_hosts = Some("backup, [2001:db8::5]:6543".into());
    saved.driver_options.channel_binding = Some("require".into());
    saved.driver_options.target_session_attrs = Some("read-write".into());
    saved.driver_options.load_balance_hosts = Some("random".into());
    saved.driver_options.application_name = Some("Orders + Sales".into());
    saved.driver_options.connect_timeout_ms = Some(5_000);
    let exported = build_postgres_uri(&saved).unwrap();
    assert_eq!(exported.omissions, UriOmissions::default());
    let parsed = parse_postgres_uri(&exported.uri).unwrap();
    assert_eq!(parsed.host, "db.internal");
    assert_eq!(parsed.port, 5433);
    assert_eq!(
        parsed.alternate_hosts.as_deref(),
        Some("backup:5433,[2001:db8::5]:6543")
    );
    assert_eq!(parsed.channel_binding.as_deref(), Some("require"));
    assert_eq!(parsed.target_session_attrs.as_deref(), Some("read-write"));
    assert_eq!(parsed.load_balance_hosts.as_deref(), Some("random"));
    assert_eq!(parsed.application_name.as_deref(), Some("Orders + Sales"));
    assert_eq!(parsed.connect_timeout_ms, Some(5000));
    assert!(parsed.password.is_none());
    assert!(parsed.ignored_params.is_empty());

    let uri =
        parse_postgres_uri("postgres://user:p%2Cass@first:5444,secondary,third:5544/db").unwrap();
    assert_eq!(
        uri.alternate_hosts.as_deref(),
        Some("secondary:5432,third:5544")
    );
    assert_eq!(uri.password.as_deref(), Some("p,ass"));
    saved.driver_options.connect_timeout_ms = Some(5100);
    assert!(build_postgres_uri(&saved).unwrap().omissions.driver_options);
}

#[test]
fn ambiguous_or_unsupported_uri_shapes_refuse_without_endpoint_normalization() {
    for uri in ["postgres://", "postgres:///db", "postgres://u@/db"] {
        assert_eq!(parse_postgres_uri(uri).unwrap_err(), UriError::MissingHost);
    }
    for uri in [
        "postgres://a,,b/db",
        "postgres://h:5432,h2:0/db",
        "postgres://h:5432,%2Ftmp/db",
        "postgres://h,a,b,c,d,e,f,g,h,i/db",
        "postgres://h/db?sslmode=disable&channel_binding=require",
        "postgres://h/db?sslmode=allow&channel_binding=require",
        "postgres://h/db?sslmode=allow&hostaddr=192.0.2.3",
        "postgres://h/db?sslmode=allow&sslrootcert=/private/ca",
        "postgres://h/db?channel_binding=invalid",
        "postgres://h/db?target_session_attrs=invalid",
        "postgres://h/db?target_session_attrs=primary&target_session_attrs=standby",
        "postgres://h/db?load_balance_hosts=shuffle",
        "postgres://h/db?channel_binding=disable&channel_binding=require",
        "postgres://h/db?connect_timeout=-1",
        "postgres://h/db?connect_timeout=4294968",
        "postgres://%2Ftmp/db?sslmode=verify-full",
        "postgres://%2Ftmp/db?hostaddr=127.0.0.1",
        "postgres:///db?host=/tmp&sslcert=/private/cert",
        "postgres:///db?host=/tmp,standby",
        "postgres://primary/db?host=other",
        "postgres://primary:4444/db?port=5432",
        "postgres://primary,backup/db?hostaddr=127.0.0.1",
        "postgres://primary/db?hostaddr=name",
        "postgres://primary/db?keepalives_idle=0",
        "postgres://[::1%25eth0]/db",
        "postgres://h:0/db",
        "postgres://h:65536/db",
        "postgres://h:/db",
        "postgres://h:+1/db",
        "postgres://::1/db",
        "postgres://h/a/b",
        "postgres://h/db/",
        "postgres://h/db#fragment",
        "postgres://h/db#",
        "postgres://h/db%",
        "postgres://h/%ZZ",
        "postgres://h/%FF",
        "postgres://%C3@h/db",
        "postgres://h/db?ignored=%F0%80%80%80",
        "postgres://h/db%00",
        "postgres://h/db?bad%0Akey=x",
        "postgres://h/db?bad=x%7F",
        "postgres://h/db?bad=%C2%85",
        "\npostgres://h/db",
        "postgres://h/\tdb",
        "postgres://h/db\r",
        "mysql://h/db",
        "host=h dbname=db",
        "postgres:h/db",
    ] {
        assert!(parse_postgres_uri(uri).is_err(), "must refuse {uri:?}");
    }
    for host in [
        "a>b",
        "a<b",
        "a^b",
        "a|b",
        "a b",
        "u@h",
        "h/path",
        "h?query",
        "h#fragment",
        "a,b",
        "h:5432",
        "%2Ftmp",
        "[h]",
        "::1%eth0",
        "h\n",
    ] {
        let mut connection = input();
        connection.host = host.into();
        assert!(
            build_postgres_uri(&connection).is_err(),
            "must refuse host {host:?}"
        );
    }
}

#[test]
fn parser_and_export_bounds_refuse_atomically_at_byte_limits() {
    let prefix = "postgres://h/db?ignored=";
    let maximum = format!("{prefix}{}", "x".repeat(MAX_URI_BYTES - prefix.len()));
    assert!(parse_postgres_uri(&maximum).is_ok());
    assert_eq!(
        parse_postgres_uri(&(maximum + "x")).unwrap_err(),
        UriError::TooLarge
    );
    for size in [256, 257] {
        let name = "x".repeat(size);
        for uri in [
            format!("postgres://{name}@h/db"),
            format!("postgres://h/{name}"),
            format!("postgres://{name}/db"),
        ] {
            assert_eq!(parse_postgres_uri(&uri).is_ok(), size == 256);
        }
        let mut connection = input();
        connection.user = name.clone();
        connection.database = name;
        assert_eq!(build_postgres_uri(&connection).is_ok(), size == 256);
    }
    for (password, expected) in [
        ("x".repeat(4096), true),
        ("界".repeat(1366), false),
        ("x".repeat(4097), false),
    ] {
        assert_eq!(
            parse_postgres_uri(&format!("postgres://u:{password}@h/db")).is_ok(),
            expected
        );
    }
    let keys = (0..32)
        .map(|i| format!("k{i}=value"))
        .collect::<Vec<_>>()
        .join("&");
    assert_eq!(
        parse_postgres_uri(&format!("postgres://h/db?{keys}"))
            .unwrap()
            .ignored_params
            .len(),
        32
    );
    assert_eq!(
        parse_postgres_uri(&format!("postgres://h/db?{keys}&more=1")).unwrap_err(),
        UriError::TooManyQueryParameters
    );
    for (key, expected) in [("%61".repeat(128), true), ("%61".repeat(129), false)] {
        assert_eq!(
            parse_postgres_uri(&format!("postgres://h/db?{key}=x")).is_ok(),
            expected
        );
    }
}

#[test]
fn secrets_never_enter_export_omission_flags_debug_or_errors() {
    let parsed = parse_postgres_uri(
        "postgres://SENTINEL_USER:SENTINEL_PASSWORD@h/SENTINEL_DB?ignored=SENTINEL_VALUE",
    )
    .unwrap();
    let debug = format!("{parsed:?}");
    assert!(!debug.contains("SENTINEL"));
    let error =
        parse_postgres_uri("postgres://u:SENTINEL_PASSWORD@h/db#SENTINEL_FRAGMENT").unwrap_err();
    assert!(!format!("{error:?}: {error}").contains("SENTINEL"));
    let mut connection = input();
    connection.tls.root_cert_path = Some("SENTINEL_CA".into());
    connection.tls.client_cert_path = Some("SENTINEL_CERT".into());
    connection.tls.client_key_path = Some("SENTINEL_KEY".into());
    connection.tls.server_name = Some("SENTINEL_SERVER".into());
    connection.driver_options.default_role = Some("SENTINEL_ROLE".into());
    let exported = build_postgres_uri(&connection).unwrap();
    assert_eq!(
        exported.omissions,
        UriOmissions {
            tls_files: true,
            tls_server_name: true,
            driver_options: true
        }
    );
    assert!(!format!("{exported:?}").contains("SENTINEL"));
    assert_eq!(exported.uri, "postgres://app_user@db.internal:5433/orders");
}

#[cfg(unix)]
#[test]
fn unix_socket_authority_and_query_forms_round_trip_the_directory_and_port() {
    let mut saved = input();
    saved.host = "/tmp/postgres sockets".into();
    saved.tls.mode = DevelopmentTlsMode::Disable;
    let exported = build_postgres_uri(&saved).unwrap();
    assert_eq!(
        exported.uri,
        "postgres://app_user@%2Ftmp%2Fpostgres%20sockets:5433/orders?sslmode=disable"
    );
    for uri in [
        exported.uri.as_str(),
        "postgresql://app_user@/orders?host=/tmp/postgres%20sockets&port=5433",
        "postgres://app_user@%2ftmp%2fpostgres%20sockets/orders?port=5433",
    ] {
        let parsed = parse_postgres_uri(uri).unwrap();
        assert_eq!(parsed.host, saved.host);
        assert_eq!(parsed.port, saved.port);
        assert_eq!(parsed.user, saved.user);
        assert_eq!(parsed.tls_mode, Some(DevelopmentTlsMode::Disable));
        assert!(parsed.ignored_params.is_empty());
    }
}

#[test]
fn libpq_hosts_and_keepalive_preserve_the_logical_tls_name() {
    let profile = parse_postgres_uri("postgres://orders.example/db?hostaddr=192.0.2.20&port=6543&sslmode=verify-full&keepalives_idle=15").unwrap();
    assert_eq!(profile.host, "192.0.2.20");
    assert_eq!(profile.server_name.as_deref(), Some("orders.example"));
    assert_eq!(profile.tls_mode, Some(DevelopmentTlsMode::VerifyFull));
    assert_eq!(profile.port, 6543);
    assert_eq!(profile.keepalive_seconds, Some(15));
    let list =
        parse_postgres_uri("postgres:///db?host=primary,replica,::1&port=5433,,5444").unwrap();
    assert_eq!(list.host, "primary");
    assert_eq!(list.port, 5433);
    assert_eq!(
        list.alternate_hosts.as_deref(),
        Some("replica:5432,[::1]:5444")
    );
}

#[test]
fn query_only_identity_and_system_roots_are_unambiguous() {
    let uri = parse_postgres_uri("postgresql://?host=db&user=ops+reader&dbname=archive&sslrootcert=system&fallback_application_name=reporting").unwrap();
    assert_eq!(uri.user, "ops+reader");
    assert_eq!(uri.database, "archive");
    assert_eq!(uri.application_name.as_deref(), Some("reporting"));
    assert_eq!(uri.tls_mode, Some(DevelopmentTlsMode::VerifyFull));
    assert!(uri.ignored_params.is_empty());
    for uri in [
        "postgres://db?sslrootcert=system&sslmode=require",
        "postgres://db?sslrootcert=system&sslrootcert=other",
        "postgres://db/one?dbname=two",
        "postgres://reader@db?user=writer",
    ] {
        assert!(parse_postgres_uri(uri).is_err());
    }
}

fn imported(text: &str) -> ParsedPostgresService {
    let PostgresImport::Settings(settings) = parse_postgres_connection(text).unwrap() else {
        panic!("expected inline PostgreSQL settings");
    };
    *settings
}

#[test]
fn uri_authorities_support_shared_or_positional_ports_without_decoding_delimiters() {
    let shared = parse_postgres_uri("postgresql://%64b%2D1,db-2,[::1]/app?port=6432").unwrap();
    assert_eq!((shared.host.as_str(), shared.port), ("db-1", 6432));
    assert_eq!(
        shared.alternate_hosts.as_deref(),
        Some("db-2:6432,[::1]:6432")
    );
    let split = parse_postgres_uri("postgresql://a,b,[::1]/db?port=6000,,6002").unwrap();
    assert_eq!(split.port, 6000);
    assert_eq!(split.alternate_hosts.as_deref(), Some("b:5432,[::1]:6002"));
    let escaped = imported("postgresql://%64b:%36%34%33%32/db?sslcertmode=disable");
    assert_eq!((escaped.host.as_str(), escaped.port), ("db", 6432));
    for input in [
        "postgresql://a,b,c/db?port=6000,6001",
        "postgresql://a,b:6432/db?port=6000,",
        "postgresql://a%2Cb/db",
        "postgresql://a%2Cb/db?sslcertmode=disable",
        "postgresql://a%3A6000/db",
        "postgresql://a%40b/db",
    ] {
        assert!(parse_postgres_connection(input).is_err(), "{input}");
    }
}

#[test]
fn paired_hostaddr_lists_preserve_a_shared_tls_identity_and_per_peer_ports() {
    for settings in [
        imported("host=db.test,db.test hostaddr=192.0.2.1,2001:db8::2 port=5433,6000 sslmode=verify-full"),
        imported("postgresql://db.test:5433,db.test:6000/db?hostaddr=192.0.2.1,2001:db8::2&sslmode=verify-full"),
        parse_postgres_service("[ha]\nhost=db.test,db.test\nhostaddr=192.0.2.1,2001:db8::2\nport=5433,6000\nsslmode=verify-full", "ha").unwrap(),
    ] {
        assert_eq!(settings.host, "192.0.2.1");
        assert_eq!(settings.port, 5433);
        assert_eq!(settings.driver_options.alternate_hosts.as_deref(), Some("[2001:db8::2]:6000"));
        assert_eq!(settings.tls.server_name.as_deref(), Some("db.test"));
        assert_eq!(settings.tls.mode, DevelopmentTlsMode::VerifyFull);
    }
    for input in [
        "host=a,b hostaddr=192.0.2.1,192.0.2.2 sslmode=verify-full",
        "host=a,a hostaddr=192.0.2.1,192.0.2.2 sslmode=allow",
        "host=a,a hostaddr=192.0.2.1,backup",
        "host=a hostaddr=192.0.2.1,192.0.2.2",
        "host=a,a hostaddr=192.0.2.1",
    ] {
        assert!(parse_postgres_connection(input).is_err(), "{input}");
    }
}

#[test]
fn scram_requires_binding_and_unsupported_transport_options_fail_without_echo() {
    let pg = imported("postgresql://ops@db/data?require_auth=scram-sha-256&channel_binding=require&sslcertmode=disable&replication=false");
    assert_eq!(
        pg.driver_options.channel_binding.as_deref(),
        Some("require")
    );
    assert!(pg.driver_options.kerberos_service.is_none());
    assert!(pg.tls.client_cert_path.is_none());
    for input in [
        "host=db require_auth=scram-sha-256",
        "host=db require_auth=scram-sha-256 channel_binding=prefer",
        "host=db require_auth=md5,scram-sha-256 channel_binding=require",
        "host=db sslcertmode=disable sslcert=/SECRET sslkey=/key",
        "host=db sslcertmode=require",
        "postgresql://db?require_auth=SECRET",
        "postgresql://db?replication=database",
        "postgresql://db?tcp_user_timeout=SECRET",
        "postgresql://db?keepalives_count=SECRET",
        "postgresql://db?krbsrvname=SECRET",
        "postgresql://db?gssdelegation=1",
    ] {
        assert!(!parse_postgres_connection(input)
            .unwrap_err()
            .contains("SECRET"));
    }
}

#[cfg(target_os = "macos")]
#[test]
fn kerberos_requires_explicit_verification_and_binds_the_service_to_its_target() {
    let pg = imported(
        "postgresql://ops@db.test/data?require_auth=gss&sslmode=verify-full&gssdelegation=0",
    );
    assert_eq!(
        pg.driver_options.kerberos_service.as_deref(),
        Some("postgres")
    );
    let base = "[prod]\nhost=db.test\nuser=ops\ndbname=data\nsslmode=verify-full\nrequire_auth=gss\nkrbsrvname=pg_prod";
    let selected = parse_postgres_service(base, "prod").unwrap();
    assert_eq!(
        selected.driver_options.kerberos_service.as_deref(),
        Some("pg_prod")
    );
    for option in [
        "host=other.test",
        "port=5433",
        "user=other",
        "dbname=other",
        "krbsrvname=other",
        "sslmode=prefer",
        "require_auth=scram-sha-256 channel_binding=require",
    ] {
        let PostgresImport::Service(req) =
            parse_postgres_connection(&format!("service=prod {option}")).unwrap()
        else {
            panic!("expected service request");
        };
        assert!(req.resolve(base).is_err(), "{option}");
    }
}

#[test]
fn kerberos_rejects_ambiguous_login_and_peer_settings() {
    for attrs in [
        "host=db.test",
        "host=192.0.2.1 sslmode=verify-full",
        "host=db.test,db2.test sslmode=verify-full",
        "host=db.test hostaddr=192.0.2.1 sslmode=verify-full",
        "host=db.test sslmode=verify-full password=SECRET",
        "host=db.test sslmode=verify-full passfile=/SECRET",
        "host=db.test sslmode=verify-full sslcert=/SECRET sslkey=/key",
        "host=db.test sslmode=verify-full krbsrvname=SECRET/host",
        "host=db.test sslmode=verify-full channel_binding=require",
        "host=db.test sslmode=verify-full gssencmode=require",
    ] {
        let text = format!("require_auth=gss user=ops dbname=data {attrs}");
        assert!(!parse_postgres_connection(&text)
            .unwrap_err()
            .contains("SECRET"));
    }
}

#[cfg(unix)]
#[test]
fn passfile_is_a_path_only_prefill_and_never_an_exported_credential() {
    for parsed in [
        imported("host=db user=ops dbname=orders passfile='/not-opened/team login'"),
        imported("postgresql://ops@db/orders?passfile=%2Fnot-opened%2Fteam%20login"),
        parse_postgres_service(
            "[team]\nhost=db\nuser=ops\ndbname=orders\npassfile=/not-opened/team login",
            "team",
        )
        .unwrap(),
    ] {
        assert!(parsed.password.is_none());
        assert_eq!(
            parsed.driver_options.passfile.as_deref(),
            Some("/not-opened/team login")
        );
        assert!(!format!("{parsed:?}").contains("not-opened"));
    }
    let mut profile = input();
    profile.driver_options.passfile = Some("/SECRET".into());
    let exported = build_postgres_uri(&profile).unwrap();
    assert!(exported.omissions.driver_options);
    assert!(!exported.uri.contains("SECRET"));
    for uri in [
        "postgres://ops:SECRET@db/orders?passfile=/file",
        "postgres://ops@db/orders?passfile=relative/SECRET",
        "postgres://ops@db/orders?passfile=/SECRET&hostaddr=192.0.2.1",
        "host=db user=ops dbname=orders passfile=/SECRET passfile=/other",
        "host=db user=ops dbname=orders passfile=/SECRET password=other",
    ] {
        assert!(!parse_postgres_connection(uri)
            .unwrap_err()
            .contains("SECRET"));
    }
}

#[cfg(unix)]
#[test]
fn service_overrides_cannot_redirect_a_password_file_login() {
    let base = "[team]\nhost=db\nuser=ops\ndbname=orders\npassfile=/SECRET\nsslmode=verify-full";
    for option in [
        "host=other",
        "port=5433",
        "user=other",
        "dbname=other",
        "passfile=/other",
        "sslmode=disable",
    ] {
        let PostgresImport::Service(request) =
            parse_postgres_connection(&format!("service=team {option}")).unwrap()
        else {
            panic!("expected service request");
        };
        assert!(!request.resolve(base).unwrap_err().contains("SECRET"));
    }
}

#[test]
fn allow_imports_explicitly_and_rejects_conflicting_security_settings() {
    for profile in [
        imported("host=db sslmode=allow"),
        imported("jdbc:postgresql://db/orders?sslmode=allow"),
        imported("postgresql://db/orders?password=example&sslmode=allow"),
        parse_postgres_service("[db]\nhost=db\nsslmode=allow", "db").unwrap(),
    ] {
        assert_eq!(profile.tls.mode, DevelopmentTlsMode::Allow);
        assert!(!profile.tls_defaulted);
    }
    let client = imported("postgresql://db/orders?sslmode=allow&sslcert=/cert&sslkey=/key");
    assert_eq!(client.tls.mode, DevelopmentTlsMode::Allow);
    assert_eq!(client.tls.client_cert_path.as_deref(), Some("/cert"));
    assert_eq!(client.tls.client_key_path.as_deref(), Some("/key"));
    for text in [
        "host=db sslmode=allow channel_binding=require",
        "postgresql://db/orders?sslmode=allow&sslcert=/cert",
        "postgresql://db/orders?sslmode=allow&ssl=true",
        "jdbc:postgresql://db/orders?ssl=true&sslmode=allow",
        "jdbc:postgresql://db/orders?sslmode=allow&ssl=true",
    ] {
        assert!(parse_postgres_connection(text).is_err(), "{text}");
    }
    let PostgresImport::Service(request) =
        parse_postgres_connection("service=db sslmode=allow").unwrap()
    else {
        panic!("expected service request");
    };
    assert!(request.resolve("[db]\nhost=db\nsslmode=require").is_err());

    let mut profile = input();
    profile.tls.mode = DevelopmentTlsMode::Allow;
    profile.driver_options.channel_binding = Some("require".into());
    assert_eq!(
        build_postgres_uri(&profile).unwrap_err(),
        UriError::InvalidChannelBinding
    );
    profile.driver_options.channel_binding = None;
    profile.tls.server_name = Some("db.example".into());
    assert_eq!(
        build_postgres_uri(&profile).unwrap_err(),
        UriError::ConflictingAllowOptions
    );
}

#[test]
fn libpq_escapes_are_not_percent_or_form_decoded() {
    let settings = imported(
        r#"host = 'primary, backup, ::1' port=6000,,5434
        user=the\ user dbname='a/b+#%2F' password='  p\'a\\ss=foo+#%1  '
        application_name=dbunk\ viewer target_session_attrs=prefer-standby
        channel_binding=require sslmode=verify-full sslrootcert='/tls/my ca.pem'
        sslcert=/tls/client.pem sslkey=/tls/client.key connect_timeout=5 keepalives_idle=17"#,
    );
    assert_eq!(settings.host, "primary");
    assert_eq!(settings.port, 6000);
    assert_eq!(settings.user, "the user");
    assert_eq!(settings.database, "a/b+#%2F");
    assert_eq!(settings.password.as_deref(), Some(r#"  p'a\ss=foo+#%1  "#));
    assert_eq!(settings.tls.mode, DevelopmentTlsMode::VerifyFull);
    assert_eq!(
        settings.tls.root_cert_path.as_deref(),
        Some("/tls/my ca.pem")
    );
    assert_eq!(
        settings.tls.client_key_path.as_deref(),
        Some("/tls/client.key")
    );
    let opts = settings.driver_options;
    assert_eq!(
        opts.alternate_hosts.as_deref(),
        Some("backup:5432,[::1]:5434")
    );
    assert_eq!(opts.application_name.as_deref(), Some("dbunk viewer"));
    assert_eq!(opts.channel_binding.as_deref(), Some("require"));
    assert_eq!(opts.target_session_attrs.as_deref(), Some("prefer-standby"));
    assert_eq!(opts.connect_timeout_ms, Some(5000));
    assert_eq!(opts.keepalive_seconds, Some(17));
    assert_eq!(imported("host=h password=''").password, None);
    assert_eq!(
        imported(r"host=h password=foo\ ").password.as_deref(),
        Some("foo ")
    );
    let ip =
        imported("host=db.example hostaddr=192.0.2.30 sslmode=require sslrootcert=/pinned.pem");
    assert_eq!(ip.host, "192.0.2.30");
    assert_eq!(ip.tls.server_name.as_deref(), Some("db.example"));
    assert_eq!(ip.tls.mode, DevelopmentTlsMode::VerifyCa);
}

#[cfg(unix)]
#[test]
fn libpq_socket_import_requires_a_single_local_endpoint_without_tls() {
    let socket = imported("host='/tmp/pg socket' port=5433 user=local");
    assert_eq!(socket.host, "/tmp/pg socket");
    assert_eq!(socket.port, 5433);
    assert_eq!(socket.tls.mode, DevelopmentTlsMode::Disable);
    for extra in [
        "sslmode=require",
        "hostaddr=192.0.2.3",
        "channel_binding=require",
    ] {
        assert!(parse_postgres_connection(&format!("host=/tmp {extra}")).is_err());
    }
}

#[test]
fn postgres_jdbc_import_preserves_tls_and_decodes_url_form_values_exactly() {
    assert_eq!(
        parse_postgres_uri("postgresql://h/db?ssl=true")
            .unwrap()
            .tls_mode,
        Some(DevelopmentTlsMode::Require)
    );
    let parsed = imported("jdbc:postgresql://a:6001,[::1]/a+b%2Bc?user=u%40x&password=p+%2B%25%3D%26&ssl=true&ApplicationName=Data+Viewer&connectTimeout=7&loadBalanceHosts=true&targetServerType=preferSecondary&currentSchema=public%2Csales&channelBinding=require&readOnly=true");
    assert_eq!(parsed.host, "a");
    assert_eq!(parsed.port, 6001);
    assert_eq!(parsed.database, "a b+c");
    assert_eq!(parsed.user, "u@x");
    assert_eq!(parsed.password.as_deref(), Some("p +%=&"));
    assert!(parsed.read_only);
    assert_eq!(parsed.tls.mode, DevelopmentTlsMode::VerifyFull);
    let driver = parsed.driver_options;
    assert_eq!(driver.application_name.as_deref(), Some("Data Viewer"));
    assert_eq!(driver.default_search_path.unwrap(), ["public", "sales"]);
    assert_eq!(driver.channel_binding.as_deref(), Some("require"));
    assert_eq!(driver.alternate_hosts.as_deref(), Some("[::1]:5432"));
    assert_eq!(driver.load_balance_hosts.as_deref(), Some("random"));
    assert_eq!(
        driver.target_session_attrs.as_deref(),
        Some("prefer-standby")
    );
    assert_eq!(driver.connect_timeout_ms, Some(7000));
    for option in ["ssl", "ssl=", "ssl=TRUE", "sslmode=verify-full&ssl=true"] {
        let local = imported(&format!("jdbc:postgresql:db?{option}"));
        assert_eq!(local.host, "localhost");
        assert_eq!(local.tls.mode, DevelopmentTlsMode::VerifyFull);
    }
    assert_eq!(
        imported("jdbc:postgresql://h/db?ssl=false").tls.mode,
        DevelopmentTlsMode::Prefer
    );
    assert_eq!(
        imported("jdbc:postgresql:db?PGHOST=db&PGPORT=5433&sslmode=disable")
            .tls
            .mode,
        DevelopmentTlsMode::Disable
    );
}

#[test]
fn pasted_service_references_are_pending_until_explicitly_resolved() {
    let file =
        "[orders]\nhost=db.example\ndbname=old\nsslmode=verify-full\npassword=SERVICE_SECRET";
    for input in [
        "service=orders dbname=archive application_name='Reports' password=PASTED_SECRET",
        "jdbc:postgresql:archive?service=orders&ApplicationName=Reports&password=PASTED_SECRET",
    ] {
        let parsed = parse_postgres_connection(input).unwrap();
        assert!(!format!("{parsed:?}").contains("SECRET"));
        let PostgresImport::Service(request) = parsed else {
            panic!("service must be pending")
        };
        assert_eq!(request.name(), "orders");
        let resolved = request.resolve(file).unwrap();
        assert_eq!(resolved.host, "db.example");
        assert_eq!(resolved.database, "archive");
        assert_eq!(resolved.password.as_deref(), Some("PASTED_SECRET"));
        assert_eq!(
            resolved.driver_options.application_name.as_deref(),
            Some("Reports")
        );
        assert_eq!(resolved.tls.mode, DevelopmentTlsMode::VerifyFull);
        assert!(request.resolve("[other]\nhost=db").is_err());
    }
    for changed in [
        "host=other",
        "hostaddr=192.0.2.2",
        "sslmode=disable",
        "sslrootcert=/untrusted.pem",
    ] {
        let PostgresImport::Service(request) =
            parse_postgres_connection(&format!("service=orders {changed}")).unwrap()
        else {
            panic!()
        };
        assert!(request.resolve(file).is_err());
    }
}

#[test]
fn paste_rejects_ambiguous_or_unsafe_settings_without_exposing_values_or_keys() {
    for input in [
        "host=db user=one user=two",
        "host=db password=SECRET password=two",
        "host=db password='SECRET",
        "host=db password='SECRET'next=x",
        "host=db password=SECRET\\",
        "host=db sslmode=require requiressl=0",
        "host=db sslmode=disable sslcert=/SECRET sslkey=/other",
        "host=db sslkey=/SECRET",
        "host=db sslmode=require sslrootcert=relative",
        "host=db servicefile=/SECRET",
        "host=db passfile=/SECRET",
        "host=db SECRET=x",
        "host=db sslpassword=SECRET",
        "host=db options='-c role=SECRET'",
        "host=db gssencmode=require",
        "host=db ssl_min_protocol_version=TLSv1.3",
        "postgresql://h/db?ssl=true&sslmode=disable",
        "postgresql://h/db?sslfactory=SECRET",
        "jdbc:postgresql://db/app?ssl=true&sslmode=require",
        "jdbc:postgresql://db/app?sslmode=disable&ssl=true",
        "jdbc:postgresql://db/app?sslmode=prefer&ssl",
        "jdbc:postgresql://db/app?ssl=unrecognized",
        "jdbc:postgresql://db/app?ssl=true&sslfactory=SECRET",
        "jdbc:postgresql://db/app?sslhostnameverifier=SECRET",
        "jdbc:postgresql://db/app?socketFactory=SECRET",
        "jdbc:postgresql://db/app?user=u&user=SECRET",
        "jdbc:postgresql://db/app?password=SECRET%00",
        "jdbc:postgresql://db/app?password=SECRET%ZZ",
        "jdbc:postgresql://user:SECRET@db/app",
        "jdbc:postgresql://db/app?readOnly=true&readOnly=false",
        "jdbc:postgresql://db/app?currentSchema=ok%2C%22oops",
    ] {
        let error = parse_postgres_connection(input).unwrap_err();
        assert!(!error.contains("SECRET"));
    }
    for input in [
        "host=db host=db user=SECRET password=SECRET",
        "jdbc:postgresql://db/app?password=SECRET",
    ] {
        assert!(!format!("{:?}", parse_postgres_connection(input).unwrap()).contains("SECRET"));
    }
    assert!(parse_postgres_connection(&format!(
        "host=db password={}",
        "a".repeat(MAX_PASSWORD_BYTES + 1)
    ))
    .is_err());
    assert!(parse_postgres_connection(&"host=db ".repeat(MAX_QUERY_PAIRS + 1)).is_err());
    assert!(parse_postgres_connection(&"a".repeat(MAX_URI_BYTES + 1)).is_err());
    assert!(matches!(
        parse_postgres_connection("postgresql://user:pass@db/dev"),
        Ok(PostgresImport::Uri(_))
    ));
}

#[test]
fn startup_settings_map_to_identical_typed_fields_from_each_source() {
    let options = "-c statement_timeout=1.5s -clock_timeout=2000us --idle-in-transaction-session-timeout=2min -c TimeZone=Europe/Berlin -c search_path=app,public -c default_transaction_read_only=on";
    let mut encoded = String::new();
    encode_component(options, &mut encoded);
    let file = format!("[app]\nhost=h\noptions={options}");
    for parsed in [
        imported(&format!("host=h options='{options}'")),
        imported(&format!("postgres://h/db?options={encoded}")),
        imported(&format!("jdbc:postgresql://h/db?options={encoded}")),
        parse_postgres_service(&file, "app").unwrap(),
    ] {
        assert!(parsed.read_only);
        assert!(parsed.tls_defaulted);
        let driver = parsed.driver_options;
        assert_eq!(driver.statement_timeout_ms, Some(1500));
        assert_eq!(driver.lock_timeout_ms, Some(2));
        assert_eq!(driver.idle_in_transaction_timeout_ms, Some(120_000));
        assert_eq!(driver.time_zone.as_deref(), Some("Europe/Berlin"));
        assert_eq!(driver.default_search_path.unwrap(), ["app", "public"]);
    }
    let escaped =
        imported(r#"host=h options='-c application_name=Data\\ Viewer -c lock_timeout=0'"#);
    assert_eq!(
        escaped.driver_options.application_name.as_deref(),
        Some("Data Viewer")
    );
    assert_eq!(escaped.driver_options.lock_timeout_ms, Some(0));
}

#[test]
fn uri_prefill_imports_tls_paths_passwords_and_explicit_service_requests_atomically() {
    let settings = imported("postgresql://ops@db.example:5434/prod?password=SENTINEL+p%2B%3D&sslmode=require&sslrootcert=%2Fprivate%2Ftrust%20store.pem&sslcert=/keys/client.crt&sslkey=/keys/client.pem");
    assert_eq!(settings.password.as_deref(), Some("SENTINEL+p+="));
    assert!(!format!("{settings:?}").contains("SENTINEL"));
    assert_eq!(settings.host, "db.example");
    assert_eq!(settings.port, 5434);
    assert_eq!(settings.user, "ops");
    assert_eq!(settings.tls.mode, DevelopmentTlsMode::VerifyCa);
    assert!(!settings.tls_defaulted);
    assert_eq!(
        settings.tls.root_cert_path.as_deref(),
        Some("/private/trust store.pem")
    );
    assert_eq!(
        settings.tls.client_key_path.as_deref(),
        Some("/keys/client.pem")
    );
    let ips = imported("postgres:///db?hostaddr=192.0.2.1,2001:db8::2&port=5432,6000");
    assert_eq!(ips.host, "192.0.2.1");
    assert_eq!(
        ips.driver_options.alternate_hosts.as_deref(),
        Some("[2001:db8::2]:6000")
    );
    let PostgresImport::Service(request) =
        parse_postgres_connection("postgresql:///orders?service=local&user=app").unwrap()
    else {
        panic!("expected explicit file selection")
    };
    let resolved = request
        .resolve("[local]\nhost=db\nsslrootcert=system\noptions=--statement-timeout=3s")
        .unwrap();
    assert_eq!(resolved.tls.mode, DevelopmentTlsMode::VerifyFull);
    assert_eq!(resolved.database, "orders");
    assert_eq!(resolved.driver_options.statement_timeout_ms, Some(3000));
}

#[test]
fn jdbc_quoted_schema_names_and_explicit_sslmode_keep_their_meaning() {
    let parsed = imported("jdbc:postgresql://h/db?currentSchema=%22Sales+Data%22%2C%22a%22%22b%22%2CPUBLIC&ssl=false&sslmode=verify-full");
    assert_eq!(
        parsed.driver_options.default_search_path.unwrap(),
        ["Sales Data", "a\"b", "public"]
    );
    assert_eq!(parsed.tls.mode, DevelopmentTlsMode::VerifyFull);
    assert!(!parsed.tls_defaulted);
    assert_eq!(
        imported("jdbc:postgresql://h/db?sslmode=disable&ssl=false")
            .tls
            .mode,
        DevelopmentTlsMode::Disable
    );
    assert_eq!(
        imported("host=h keepalives=1 keepalives_idle=20")
            .driver_options
            .keepalive_seconds,
        Some(20)
    );
}

#[test]
fn keepalives_round_trip_without_implicitly_disabling_timers() {
    let mut profile = input();
    profile.driver_options =
        imported("host=h keepalives=1 keepalives_idle=13 keepalives_interval=7 keepalives_count=4")
            .driver_options;
    let uri = build_postgres_uri(&profile).unwrap();
    assert!(!uri.omissions.driver_options);
    let parsed = parse_postgres_uri(&uri.uri).unwrap();
    assert_eq!(parsed.keepalives, Some(true));
    assert_eq!(parsed.keepalive_seconds, Some(13));
    assert_eq!(parsed.keepalive_interval_seconds, Some(7));
    assert_eq!(parsed.keepalive_count, Some(4));
    for text in [
        "postgresql://h/db?keepalives=0",
        "jdbc:postgresql://h/db?tcpKeepAlive=false",
    ] {
        assert_eq!(imported(text).driver_options.keepalives, Some(false));
    }
    for text in [
        "host=h keepalives=0 keepalives_interval=3",
        "postgresql://h/db?keepalives_count=0",
        "host=h keepalives_count=4294967295",
        "postgresql://h/db?keepalives_interval=1&keepalives_interval=2",
    ] {
        assert!(parse_postgres_connection(text).is_err());
    }
}

#[test]
fn unsafe_or_lossy_startup_options_are_rejected_without_echoing_secrets() {
    for text in [
        "host=h options='-c role=SECRET'",
        "host=h options='-c statement_timeout=1;SELECT'",
        "host=h options='-c lock_timeout=2147483648'",
        "host=h options='-c statement_timeout=1us'",
        "host=h options='-c statement_timeout=1 -cstatement_timeout=2'",
        "host=h options='--session-preload-libraries=SECRET'",
        "host=h options='-c default_transaction_read_only=off'",
        "host=h options='-c search_path=ok,,other'",
        "host=h options='-c search_path=\"has,comma\"'",
        "host=h keepalives=0 keepalives_idle=120",
        "postgresql://u:SECRET@db/d?password=other",
        "postgresql://h/db?sslmode=disable&sslrootcert=/SECRET",
        "postgresql://h/db?sslkey=/SECRET&sslmode=verify-full",
        "postgresql://h/db?options=-c%20role%3DSECRET",
        "postgresql://h/db?client_encoding=LATIN1",
        "jdbc:postgresql://h/db?currentSchema=public&options=-c+search_path%3Dother",
        "jdbc:postgresql://h/db?readOnly=false&options=-c+default_transaction_read_only%3Don",
        "jdbc:postgresql://h/db?ssl=false&ssl=true",
    ] {
        let error = parse_postgres_connection(text).unwrap_err();
        assert!(!error.contains("SECRET"));
    }
}

#[test]
fn service_import_allows_stricter_verification_without_redirecting_credentials() {
    let profile = "[local]\nhost=db\npassword=SECRET";
    let PostgresImport::Service(request) =
        parse_postgres_connection("jdbc:postgresql:app?service=local&ssl=true").unwrap()
    else {
        panic!("expected an explicit service file");
    };
    let verified = request.resolve(profile).unwrap();
    assert_eq!(verified.tls.mode, DevelopmentTlsMode::VerifyFull);
    assert_eq!(verified.password.as_deref(), Some("SECRET"));
    assert_eq!(
        parse_postgres_service(&format!("{profile}\nrequiressl=1"), "local")
            .unwrap()
            .tls
            .mode,
        DevelopmentTlsMode::Require
    );
    assert!(parse_postgres_service(
        &format!("{profile}\nrequiressl=0\nsslmode=verify-full"),
        "local"
    )
    .is_err());
}

#[test]
fn direct_tls_requires_encryption_and_survives_import_and_export() {
    for raw in [
        "postgresql://db/orders?sslmode=verify-full&sslnegotiation=direct",
        "jdbc:postgresql://db/orders?sslmode=verify-full&sslNegotiation=direct",
        "host=db sslmode=verify-full sslnegotiation=direct",
    ] {
        let connection = imported(raw);
        assert_eq!(
            connection.driver_options.ssl_negotiation.as_deref(),
            Some("direct")
        );
    }
    let mut connection = input();
    connection.tls.mode = DevelopmentTlsMode::Require;
    connection.driver_options.ssl_negotiation = Some("direct".into());
    let exported = build_postgres_uri(&connection).unwrap();
    assert_eq!(
        parse_postgres_uri(&exported.uri)
            .unwrap()
            .ssl_negotiation
            .as_deref(),
        Some("direct")
    );
    for mode in ["disable", "allow", "prefer"] {
        assert!(parse_postgres_connection(&format!(
            "host=db sslmode={mode} sslnegotiation=direct"
        ))
        .is_err());
    }
    assert!(
        parse_postgres_connection("host=db sslmode=verify-full sslnegotiation=unknown").is_err()
    );
}

#[cfg(target_os = "macos")]
#[test]
fn gss_encryption_round_trips_and_does_not_enable_unprotected_uri_import() {
    let mut pg = input();
    pg.tls.mode = DevelopmentTlsMode::Disable;
    pg.driver_options.gss_encryption = true;
    pg.driver_options.kerberos_service = Some("reports".into());
    let uri = build_postgres_uri(&pg).unwrap().uri;
    assert!(uri.contains("gssencmode=require"));
    assert!(uri.contains("require_auth=gss"));
    assert!(parse_postgres_uri(&uri).is_err());
    let parsed = imported(&uri);
    assert_eq!(
        parsed.driver_options.kerberos_service.as_deref(),
        Some("reports")
    );
    assert!(parsed.driver_options.gss_encryption);
    assert_eq!(parsed.tls.mode, DevelopmentTlsMode::Disable);
    let required = imported("host=db.test user=ops gssencmode=require");
    assert_eq!(
        required.driver_options.kerberos_service.as_deref(),
        Some("postgres")
    );
    assert!(required.driver_options.gss_encryption);
    let request = ServiceRequest::new("example".into()).unwrap();
    let service = "[example]\nhost=db.test\nuser=ops\ngssencmode=require";
    assert!(
        request
            .resolve(service)
            .unwrap()
            .driver_options
            .gss_encryption
    );
    for option in [
        "password=SECRET",
        "sslmode=verify-full",
        "passfile=/SECRET",
        "require_auth=scram-sha-256",
        "channel_binding=require",
        "hostaddr=192.0.2.1",
        "gssdelegation=1",
    ] {
        assert!(!parse_postgres_connection(&format!(
            "host=db.test user=ops gssencmode=require {option}"
        ))
        .unwrap_err()
        .contains("SECRET"));
    }
}

#[test]
fn tls_version_bounds_survive_secure_imports_and_password_free_export() {
    let mut profile = input();
    profile.tls.mode = DevelopmentTlsMode::VerifyFull;
    profile.driver_options.ssl_min_protocol_version = Some("TLSv1.2".into());
    profile.driver_options.ssl_max_protocol_version = Some("TLSv1.3".into());
    let exported = build_postgres_uri(&profile).unwrap();
    assert!(!exported.omissions.driver_options);
    let basic = parse_postgres_uri(&exported.uri).unwrap();
    assert_eq!(basic.ssl_min_protocol_version.as_deref(), Some("TLSv1.2"));
    assert_eq!(basic.ssl_max_protocol_version.as_deref(), Some("TLSv1.3"));
    assert!(basic.ignored_params.is_empty());
    for parsed in [
        imported(&exported.uri),
        imported("host=db sslmode=verify-full ssl_min_protocol_version=TLSv1.2 ssl_max_protocol_version=TLSv1.3"),
        imported("jdbc:postgresql://db/app?ssl=true&sslMinProtocolVersion=TLSv1.2&sslMaxProtocolVersion=TLSv1.3"),
        parse_postgres_service("[app]\nhost=db\nsslrootcert=system\nssl_min_protocol_version=TLSv1.2\nssl_max_protocol_version=TLSv1.3","app").unwrap()
    ]{
        assert_eq!(parsed.tls.mode,DevelopmentTlsMode::VerifyFull);
        assert_eq!(parsed.driver_options.ssl_min_protocol_version.as_deref(),Some("TLSv1.2"));
        assert_eq!(parsed.driver_options.ssl_max_protocol_version.as_deref(),Some("TLSv1.3"));
    }
    let no_ceiling=imported("postgresql://db/app?sslmode=require&ssl_min_protocol_version=TLSv1.3&ssl_max_protocol_version=");
    assert_eq!(
        no_ceiling
            .driver_options
            .ssl_min_protocol_version
            .as_deref(),
        Some("TLSv1.3")
    );
    assert!(no_ceiling.driver_options.ssl_max_protocol_version.is_none());
}

#[test]
fn tls_bounds_never_allow_plaintext_fallback_or_weaken_a_named_service() {
    for query in [
        "ssl_min_protocol_version=TLSv1.3",
        "sslmode=disable&ssl_max_protocol_version=TLSv1.2",
        "sslmode=allow&ssl_min_protocol_version=TLSv1.3",
        "sslmode=prefer&ssl_min_protocol_version=TLSv1.2",
        "sslmode=require&ssl_min_protocol_version=TLSv1.1",
        "sslmode=require&ssl_min_protocol_version=TLSv1.3&ssl_max_protocol_version=TLSv1.2",
        "sslmode=verify-full&ssl_max_protocol_version=&ssl_max_protocol_version=TLSv1.2",
        "sslmode=verify-full&ssl_max_protocol_version=SECRET",
    ] {
        let uri = format!("postgresql://db/app?{query}");
        assert!(parse_postgres_uri(&uri).is_err());
        let error = parse_postgres_connection(&uri).unwrap_err();
        assert!(!error.contains("SECRET"));
    }
    for input in [
        "host=/var/run/postgresql ssl_max_protocol_version=TLSv1.3",
        "host=db.example user=ops gssencmode=require ssl_min_protocol_version=TLSv1.3",
        "jdbc:postgresql://db/app?ssl=true&sslMinProtocolVersion=TLSv1.3&ssl_min_protocol_version=TLSv1.2",
        "jdbc:postgresql://db/app?ssl=true&protocolVersion=TLSv1.3",
    ]{assert!(parse_postgres_connection(input).is_err());}
    let PostgresImport::Service(request) =
        parse_postgres_connection("service=app ssl_min_protocol_version=TLSv1.2").unwrap()
    else {
        panic!()
    };
    assert!(request.resolve("[app]\nhost=db\nsslmode=verify-full\nssl_min_protocol_version=TLSv1.3\npassword=SECRET").is_err());
    let mut profile = input();
    profile.tls.mode = DevelopmentTlsMode::Allow;
    profile.driver_options.ssl_max_protocol_version = Some("TLSv1.3".into());
    assert_eq!(
        build_postgres_uri(&profile).unwrap_err(),
        UriError::InvalidProtocolVersion
    );
}
