use super::*;

fn form() -> DevelopmentPostgresConnection {
    DevelopmentPostgresConnection {
        name: "General".into(),
        host: "user-selected.invalid".into(),
        port: 5432,
        database: "user_database".into(),
        user: "user_name".into(),
        environment: DevelopmentEnvironment::Development,
        safe_mode: DevelopmentSafeMode::Protected,
        read_only: true,
        tls: Default::default(),
        driver_options: Default::default(),
        ssh_tunnel: None,
    }
}

#[test]
fn general_authority_accepts_only_bounded_direct_metadata() {
    let authority = Authority {
        capability: EndpointCapability::GeneralPostgres,
        profile_id: uuid::Uuid::new_v4().to_string(),
    };
    let connection = form().into_stored("owned".into(), None).unwrap();
    assert!(authority.permits(&connection));
    let StoredConnection::PostgreSQL(pg) = connection else {
        unreachable!()
    };
    let mut default_port = pg.clone();
    default_port.port = 0;
    assert_eq!(default_port.effective_port(), 5432);
    assert!(authority.permits(&StoredConnection::PostgreSQL(default_port)));
    let mut bad_form = form();
    bad_form.port = 0;
    assert!(bad_form.into_stored("id".into(), None).is_err());
    for field in [
        "ssh", "empty", "nul", "role", "search", "tls-path", "tls-name",
    ] {
        let mut changed = pg.clone();
        match field {
            "ssh" => changed.ssh_tunnel.enabled = true,
            "empty" => changed.host = " ".into(),
            "nul" => changed.database = "a\0b".into(),
            "role" => changed.driver_options.as_mut().unwrap().default_role = Some("x".repeat(257)),
            "search" => {
                changed.driver_options.as_mut().unwrap().default_search_path =
                    Some(vec!["x".into(); 65])
            }
            "tls-path" => {
                changed.tls_options.as_mut().unwrap().root_cert_path = Some("x".repeat(4097))
            }
            "tls-name" => changed.tls_options.as_mut().unwrap().server_name = Some("a\0b".into()),
            _ => unreachable!(),
        }
        assert!(
            !authority.permits(&StoredConnection::PostgreSQL(changed)),
            "{field}"
        );
    }
    let mut json = serde_json::to_value(StoredConnection::PostgreSQL(pg)).unwrap();
    json["engine"] = "MySQL".into();
    // Plan 031: general profiles admit every engine within field limits.
    let foreign: StoredConnection = serde_json::from_value(json).unwrap();
    assert!(authority.permits(&foreign));
}

#[test]
fn tls_limits_match_saved_and_loaded_metadata_without_file_access() {
    let mut input = form();
    input.tls.root_cert_path = Some("x".repeat(4096));
    input.tls.client_cert_path = Some("é".repeat(2048));
    input.tls.client_key_path = Some("not-an-existing-path".into());
    input.tls.server_name = Some("x".repeat(256));
    assert!(supported_fields(
        &input.clone().into_stored("id".into(), None).unwrap()
    ));
    for field in ["root", "certificate", "key", "name", "nul"] {
        let mut changed = input.clone();
        match field {
            "root" => changed.tls.root_cert_path.as_mut().unwrap().push('x'),
            "certificate" => changed.tls.client_cert_path.as_mut().unwrap().push('é'),
            "key" => changed.tls.client_key_path = Some("x".repeat(4097)),
            "name" => changed.tls.server_name.as_mut().unwrap().push('x'),
            "nul" => changed.tls.client_key_path = Some("a\0b".into()),
            _ => unreachable!(),
        }
        assert!(changed.into_stored("id".into(), None).is_err(), "{field}");
    }
}

#[test]
fn profile_deadlines_apply_to_login_and_health_checks() {
    use std::time::Duration;
    for (ms, login, health) in [
        (None, 10_000, 5_000),
        (Some(350), 350, 350),
        (Some(25_000), 25_000, 5_000),
        (Some(180_000), 120_000, 5_000),
    ] {
        let mut input = form();
        input.driver_options.connect_timeout_ms = ms;
        let profile = input.into_stored("owned".into(), None).unwrap();
        assert_eq!(probe_limit(&profile, false), Duration::from_millis(login));
        assert_eq!(probe_limit(&profile, true), Duration::from_millis(health));
    }
}

#[tokio::test]
async fn probe_cleanup_expires_at_original_deadline_and_joins_hung_driver() {
    use std::sync::atomic::{AtomicBool, Ordering};
    struct Finished(Arc<AtomicBool>);
    impl Drop for Finished {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }
    let tasks = crate::postgres::dedicated::DriverJoins::default();
    let done = Arc::new(AtomicBool::new(false));
    let finished = Finished(done.clone());
    tasks.track_task(tokio::spawn(async move {
        let _finished = finished;
        std::future::pending::<()>().await;
    }));
    let deadline = tokio::time::Instant::now();
    assert!(!tokio::time::timeout(
        std::time::Duration::from_secs(1),
        settle_probe(&tasks, std::future::pending(), deadline)
    )
    .await
    .unwrap());
    assert!(
        done.load(Ordering::SeqCst),
        "result requires observed driver termination"
    );
    assert!(
        settle_probe(
            &crate::postgres::dedicated::DriverJoins::default(),
            async {},
            tokio::time::Instant::now() + std::time::Duration::from_secs(1)
        )
        .await
    );
}

#[tokio::test]
async fn postgres_session_settings_survive_storage_and_native_admission() {
    let mut input = form();
    input.driver_options.application_name = Some("catalog / O'Brien".into());
    input.driver_options.time_zone = Some("Asia/Kolkata".into());
    input.driver_options.lock_timeout_ms = Some(0);
    let stored = input.into_stored("settings".into(), None).unwrap();
    let (_directory, state) = crate::test_app_state().await;
    crate::storage::upsert_connection(&state.pool, &stored)
        .await
        .unwrap();
    let (loaded, valid) = crate::storage::read_native_connection_by_id(&state.pool, "settings")
        .await
        .unwrap()
        .unwrap();
    assert!(valid && supported_fields(&loaded));
    let StoredConnection::PostgreSQL(pg) = loaded else {
        unreachable!()
    };
    let options = DevelopmentPostgresConnection::from_stored(&pg).driver_options;
    assert_eq!(
        options.application_name.as_deref(),
        Some("catalog / O'Brien")
    );
    assert_eq!(options.time_zone.as_deref(), Some("Asia/Kolkata"));
    assert_eq!(options.lock_timeout_ms, Some(0));
}

#[test]
fn postgres_session_settings_have_the_same_bounds_on_save_and_load() {
    let mut input = form();
    input.driver_options.application_name = Some("x".repeat(63));
    input.driver_options.lock_timeout_ms = Some(i32::MAX as u32);
    let mut stored = input.clone().into_stored("id".into(), None).unwrap();
    assert!(supported_fields(&stored));
    input.driver_options.lock_timeout_ms = Some(u32::MAX);
    assert!(input.clone().into_stored("id".into(), None).is_err());
    input.driver_options.lock_timeout_ms = None;
    input.driver_options.application_name = Some("x".repeat(64));
    assert!(input.clone().into_stored("id".into(), None).is_err());
    input.driver_options.application_name = None;
    input.driver_options.time_zone = Some("UTC\n".into());
    assert!(input.into_stored("id".into(), None).is_err());
    let StoredConnection::PostgreSQL(pg) = &mut stored else {
        unreachable!()
    };
    pg.driver_options.as_mut().unwrap().time_zone = Some("UTC\0".into());
    assert!(!supported_fields(&stored));
}
