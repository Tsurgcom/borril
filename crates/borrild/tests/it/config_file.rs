use borril_runtime::{Limit, LimitName, LimitSource, Profile};
use borrild::launch::{DaemonOptions, LogFormat};
use std::path::PathBuf;

fn example() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("borril.example.toml")
}

fn prepare(args: &[&str]) -> Result<DaemonOptions, String> {
    let mut opts = DaemonOptions::parse(args.iter().map(|s| s.to_string()))?.expect("not --help");
    opts.prepare()?;
    Ok(opts)
}

#[test]
fn the_example_config_file_parses_and_matches_the_built_in_table() {
    for profile in ["development", "production"] {
        let opts = prepare(&[
            "--config",
            example().to_str().unwrap(),
            "--profile",
            profile,
        ])
        .unwrap();
        let prepared = opts.prepared.as_ref().unwrap();
        let built_in = borril_runtime::EffectiveLimits::for_profile(profile.parse().unwrap());
        for (name, value, source) in prepared.limits.entries() {
            assert_eq!(value, built_in.get(name), "{profile} {}", name.key());
            let expected = if profile == "development" && name == LimitName::TurnModelCalls {
                LimitSource::BuiltIn
            } else {
                LimitSource::ConfigFile
            };
            assert_eq!(source, expected, "{profile} {}", name.key());
        }
    }
}

#[test]
fn flags_beat_the_config_file_and_production_defaults_to_json_logs() {
    let dir = std::env::temp_dir().join(format!("borrild_cfg_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("borril.toml");
    std::fs::write(
        &path,
        "profile = \"production\"\n[production.limits]\nmax_steps_per_turn = 20\n\
         [daemon]\nsandbox = false\nallowed_uids = [1234]\n",
    )
    .unwrap();
    let opts = prepare(&[
        "--config",
        path.to_str().unwrap(),
        "--max-steps-per-turn",
        "unlimited",
        "--max-turn-spend-usd",
        "1.5",
    ])
    .unwrap();
    let prepared = opts.prepared.as_ref().unwrap();
    assert_eq!(prepared.profile, Profile::Production);
    assert_eq!(
        prepared.limits.entry(LimitName::StepsPerTurn),
        (Limit::Unlimited, LimitSource::Flag)
    );
    assert_eq!(
        prepared.limits.get(LimitName::TurnSpend),
        Limit::At(1_500_000)
    );
    assert_eq!(opts.log_format, Some(LogFormat::Json));
    assert!(!opts.builtin_plugins.sandbox_enabled);
    assert_eq!(opts.config.allowed_uids, vec![1234]);
    assert_eq!(opts.db, None);

    std::fs::write(&path, "[daemon]\nsandbox_rot = \"/x\"\n").unwrap();
    let err = prepare(&["--config", path.to_str().unwrap()]).unwrap_err();
    assert!(err.contains("sandbox_rot"), "{err}");

    std::fs::write(&path, "[daemon]\nmax_inflight_requests = 8\n").unwrap();
    let from_file = prepare(&["--config", path.to_str().unwrap()]).unwrap();
    assert_eq!(from_file.max_inflight_requests, Some(8));
    let from_flag = prepare(&[
        "--config",
        path.to_str().unwrap(),
        "--max-inflight-requests",
        "3",
    ])
    .unwrap();
    assert_eq!(from_flag.max_inflight_requests, Some(3));
    std::fs::write(&path, "[daemon]\nmax_inflight_requests = 0\n").unwrap();
    let err = prepare(&["--config", path.to_str().unwrap()]).unwrap_err();
    assert!(err.contains("max_inflight_requests"), "{err}");
    let err = prepare(&[
        "--config",
        path.to_str().unwrap(),
        "--max-inflight-requests",
        "3",
    ])
    .unwrap_err();
    assert!(err.contains("max_inflight_requests"), "{err}");
    assert!(prepare(&["--max-inflight-requests", "0"]).is_err());

    std::fs::write(&path, "[daemon]\npython_max_memory_mib = 128\n").unwrap();
    let from_file = prepare(&["--config", path.to_str().unwrap()]).unwrap();
    assert_eq!(
        from_file.builtin_plugins.python_limits.max_memory_bytes,
        128 << 20
    );
    let from_flag = prepare(&[
        "--config",
        path.to_str().unwrap(),
        "--python-max-memory-mib",
        "64",
    ])
    .unwrap();
    assert_eq!(
        from_flag.builtin_plugins.python_limits.max_memory_bytes,
        64 << 20
    );
    std::fs::write(&path, "[daemon]\npython_max_memory_mib = 1\n").unwrap();
    let err = prepare(&["--config", path.to_str().unwrap()]).unwrap_err();
    assert!(err.contains("python_max_memory_mib"), "{err}");
    std::fs::remove_dir_all(&dir).unwrap();
}

async fn launch_error(args: &[&str]) -> String {
    let opts = DaemonOptions::parse(args.iter().map(|s| s.to_string()))
        .unwrap()
        .expect("not --help");
    match borrild::launch::launch(opts).await {
        Ok(_) => panic!("production launched with {args:?}"),
        Err(error) => error.to_string(),
    }
}

#[tokio::test]
async fn production_refuses_a_memory_database_and_a_temporary_sandbox() {
    assert_eq!(
        launch_error(&["--profile", "production"]).await,
        "the production profile needs a durable database: pass --db PATH or --db postgres://URL"
    );
    assert_eq!(
        launch_error(&["--profile", "production", "--db", ":memory:"]).await,
        "the production profile needs a durable database, not :memory:: pass --db PATH or --db postgres://URL"
    );
    let db = std::env::temp_dir().join(format!("borril-prod-{}.db", std::process::id()));
    assert_eq!(
        launch_error(&["--profile", "production", "--db", db.to_str().unwrap()]).await,
        "the production profile needs a lasting sandbox directory: pass --sandbox-root DIR, or turn the sandbox off with --no-sandbox; a temporary directory loses the workspaces on restart"
    );
    assert!(!db.exists(), "nothing is opened before the checks pass");
}

fn v16_database(dir: &std::path::Path) -> PathBuf {
    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../borril-runtime/tests/fixtures/schema/v16.sqlite.sql");
    let path = dir.join("app.db");
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch(&std::fs::read_to_string(fixture).unwrap())
        .unwrap();
    conn.pragma_update(None, "user_version", 16).unwrap();
    path
}

fn borrild(args: &[&str]) -> (i32, String, String) {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_borrild"))
        .args(args)
        .env_remove("BORRIL_CONFIG")
        .env_remove("BORRIL_PROFILE")
        .env_remove("BORRIL_DB")
        .output()
        .unwrap();
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn borrild_upgrade_checks_then_upgrades_after_a_backup_and_production_waits_for_it() {
    let dir = std::env::temp_dir().join(format!("borril-upgrade-cli-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db = v16_database(&dir);
    let db_arg = db.to_str().unwrap();
    let sandbox = dir.join("sandbox");

    let (code, stdout, _) = borrild(&["upgrade", "--db", db_arg, "--check"]);
    assert_eq!(code, 0, "{stdout}");
    assert!(stdout.contains("schema: 16"), "{stdout}");
    assert!(stdout.contains("  schema 17: "), "{stdout}");
    assert!(stdout.contains("  schema 18: "), "{stdout}");
    assert!(stdout.contains("  schema 19: "), "{stdout}");
    assert!(stdout.contains("  schema 20: "), "{stdout}");
    assert!(stdout.contains("  schema 21: "), "{stdout}");
    assert!(stdout.contains("  schema 22: "), "{stdout}");
    assert!(stdout.contains("  schema 23: "), "{stdout}");
    assert!(stdout.contains("nothing changed (--check)"), "{stdout}");
    assert!(!dir.join("app.db.schema16.bak").exists());

    let (code, _, stderr) = borrild(&[
        "--profile",
        "production",
        "--db",
        db_arg,
        "--sandbox-root",
        sandbox.to_str().unwrap(),
        "--socket",
        dir.join("s.sock").to_str().unwrap(),
    ]);
    assert_eq!(code, 1, "{stderr}");
    assert!(
        stderr.contains("it is not upgraded on open here: run borrild upgrade --db"),
        "{stderr}"
    );

    let (code, stdout, stderr) = borrild(&["upgrade", "--db", db_arg]);
    assert_eq!(code, 0, "{stdout}{stderr}");
    assert!(stdout.contains("(verified)"), "{stdout}");
    assert!(stdout.contains("upgraded from schema 16 to 23"), "{stdout}");
    assert!(dir.join("app.db.schema16.bak").is_file());

    let (code, stdout, _) = borrild(&["upgrade", "--db", db_arg, "--check"]);
    assert_eq!(code, 0);
    assert!(stdout.contains("up to date"), "{stdout}");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn the_coding_root_comes_from_the_config_file_unless_a_flag_names_one() {
    let dir = std::env::temp_dir().join(format!("borrild_coding_{}", std::process::id()));
    std::fs::create_dir_all(dir.join("proj")).unwrap();
    std::fs::create_dir_all(dir.join("other")).unwrap();
    let path = dir.join("borril.toml");
    std::fs::write(
        &path,
        "[daemon]\ncoding_root = \"proj\"\ncoding_sandbox = true\n",
    )
    .unwrap();
    let from_file = prepare(&["--config", path.to_str().unwrap()]).unwrap();
    assert_eq!(
        from_file.builtin_plugins.coding_root.as_deref(),
        Some(dir.join("proj").as_path())
    );
    assert!(from_file.builtin_plugins.coding_sandbox);
    let other = dir.join("other");
    let flagged = prepare(&[
        "--config",
        path.to_str().unwrap(),
        "--coding-root",
        other.to_str().unwrap(),
    ])
    .unwrap();
    assert_eq!(
        flagged.builtin_plugins.coding_root.as_deref(),
        Some(other.as_path())
    );
    std::fs::write(&path, "[daemon]\ncoding_root = \"missing\"\n").unwrap();
    assert!(prepare(&["--config", path.to_str().unwrap()]).is_err());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn the_db_schema_comes_from_the_config_file_unless_a_flag_names_one() {
    let dir = std::env::temp_dir().join(format!("borrild_db_schema_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("borril.toml");
    std::fs::write(&path, "[daemon]\ndb_schema = \"support_desk\"\n").unwrap();
    let from_file = prepare(&["--config", path.to_str().unwrap()]).unwrap();
    assert_eq!(from_file.db_schema.as_deref(), Some("support_desk"));
    let flagged = prepare(&["--config", path.to_str().unwrap(), "--db-schema", "billing"]).unwrap();
    assert_eq!(flagged.db_schema.as_deref(), Some("billing"));
    assert_eq!(prepare(&[]).unwrap().db_schema, None);
    for bad in ["", "Billing", "bill-ing", "pg_x", "x\";drop"] {
        assert!(prepare(&["--db-schema", bad]).is_err(), "{bad}");
    }
    assert!(prepare(&["--db-schema"]).is_err());
    std::fs::write(&path, "[daemon]\ndb_schema = \"Bad Name\"\n").unwrap();
    let error = prepare(&["--config", path.to_str().unwrap()]).unwrap_err();
    assert!(error.contains("db_schema"), "{error}");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn the_tcp_listener_comes_from_the_config_file_with_paths_beside_it() {
    let dir = std::env::temp_dir().join(format!("borrild_tcp_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("borril.toml");
    std::fs::write(
        &path,
        "[daemon]\nlisten = \"0.0.0.0:7443\"\ntls_cert = \"tls/cert.pem\"\ntls_key = \"tls/key.pem\"\nauth_token_file = \"token\"\n",
    )
    .unwrap();
    let opts = prepare(&["--config", path.to_str().unwrap()]).unwrap();
    assert_eq!(opts.tcp.listen.as_deref(), Some("0.0.0.0:7443"));
    assert_eq!(opts.tcp.tls_cert, Some(dir.join("tls/cert.pem")));
    assert_eq!(opts.tcp.auth_token_file, Some(dir.join("token")));
    assert!(!opts.tcp.plaintext);
    let flagged = prepare(&[
        "--config",
        path.to_str().unwrap(),
        "--listen",
        "127.0.0.1:9000",
    ])
    .unwrap();
    assert_eq!(flagged.tcp.listen.as_deref(), Some("127.0.0.1:9000"));
    let error = prepare(&["--stdio", "--listen", "127.0.0.1:9000"]).unwrap_err();
    assert!(error.contains("--stdio and --listen"), "{error}");
    let socket = dir.join("d.sock");
    let socket = socket.to_str().unwrap();
    let (code, _, stderr) = borrild(&[
        "--socket",
        socket,
        "--db",
        ":memory:",
        "--listen",
        "0.0.0.0:7443",
        "--listen-plaintext",
    ]);
    assert_eq!(code, 2, "{stderr}");
    assert!(stderr.contains("loopback"), "{stderr}");
    let (code, _, stderr) = borrild(&[
        "--socket",
        socket,
        "--db",
        ":memory:",
        "--listen",
        "127.0.0.1:7443",
        "--listen-plaintext",
    ]);
    assert_eq!(code, 2, "{stderr}");
    assert!(stderr.contains("needs an auth token"), "{stderr}");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn a_db_schema_is_refused_for_sqlite_and_memory() {
    let error = launch_error(&["--db", ":memory:", "--db-schema", "support"]).await;
    assert!(
        error.contains("--db-schema needs a postgres:// database"),
        "{error}"
    );
    let dir = std::env::temp_dir().join(format!("borrild_db_schema_sqlite_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("app.db");
    let (code, _, stderr) = borrild(&[
        "upgrade",
        "--db",
        db.to_str().unwrap(),
        "--db-schema",
        "support",
        "--check",
    ]);
    assert_eq!(code, 2, "{stderr}");
    assert!(
        stderr.contains("--db-schema needs a postgres:// database"),
        "{stderr}"
    );
    assert!(!db.exists());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_db_schema_is_created_and_used_beside_another_in_one_database() {
    let Ok(url) = std::env::var("BORRIL_TEST_POSTGRES_URL") else {
        eprintln!("skipped: BORRIL_TEST_POSTGRES_URL is not set");
        return;
    };
    let first = format!("borrild_s_{}", uuid::Uuid::new_v4().simple());
    let second = format!("borrild_s_{}", uuid::Uuid::new_v4().simple());
    let launch_in = |schema: String| {
        let url = url.clone();
        async move {
            let opts = DaemonOptions::parse(
                ["--db", &url, "--db-schema", &schema, "--no-sandbox"]
                    .iter()
                    .map(|s| s.to_string()),
            )
            .unwrap()
            .expect("not --help");
            borrild::launch::launch(opts).await.unwrap()
        }
    };
    let status = |schema: String| {
        let url = url.clone();
        async move {
            borril_runtime::PostgresStore::schema_status(
                &url,
                &borril_runtime::PostgresOptions {
                    schema: Some(schema),
                    ..borril_runtime::PostgresOptions::default()
                },
            )
            .await
            .unwrap()
        }
    };
    assert_eq!(status(first.clone()).await.current, 0);
    let a = launch_in(first.clone()).await;
    assert!(a.db.to_string().ends_with(&format!("(schema {first})")));
    let b = launch_in(second.clone()).await;
    for schema in [&first, &second] {
        let found = status(schema.clone()).await;
        assert_eq!(found.current, found.target, "{schema}");
    }
    let (code, stdout, stderr) =
        borrild(&["upgrade", "--db", &url, "--db-schema", &first, "--check"]);
    assert_eq!(code, 0, "{stdout}{stderr}");
    assert!(stdout.contains("up to date"), "{stdout}");
    drop(a);
    drop(b);
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    for schema in [&first, &second] {
        borril_runtime::store::postgres::drop_schema(&url, schema)
            .await
            .unwrap();
    }
}

#[test]
fn a_models_flag_file_is_layered_over_the_config_file_models() {
    let dir = std::env::temp_dir().join(format!("borrild_models_cfg_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let catalog = |window: u32| {
        format!(
            r#"{{"version": 1, "providers": {{"scripted": {{"models": {{"layered": {{"context_window": {window}}}}}}}}}}}"#
        )
    };
    std::fs::write(dir.join("config.json"), catalog(1000)).unwrap();
    std::fs::write(dir.join("flag.json"), catalog(2000)).unwrap();
    let path = dir.join("borril.toml");
    std::fs::write(&path, "[daemon]\nmodels = [\"config.json\"]\n").unwrap();
    let flag = dir.join("flag.json");
    let opts = prepare(&[
        "--config",
        path.to_str().unwrap(),
        "--models",
        flag.to_str().unwrap(),
    ])
    .unwrap();
    assert_eq!(opts.models_files, vec![dir.join("config.json"), flag]);
    let merged = borril_providers::ModelCatalog::empty();
    for file in &opts.models_files {
        merged.merge_file(file).unwrap();
    }
    assert_eq!(
        merged
            .resolve_model(Some("scripted"), "layered")
            .context_window,
        2000
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_read_only_launch_creates_no_checkpoint_repository() {
    let dir =
        std::env::temp_dir().join(format!("borrild_ro_ckpt_{}", uuid::Uuid::new_v4().simple()));
    let project = dir.join("project");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(project.join("a.txt"), "a").unwrap();
    let checkpoints = dir.join("checkpoints");
    let db = dir.join("missing.db");
    let opts = DaemonOptions::parse(
        [
            "--db",
            db.to_str().unwrap(),
            "--no-sandbox",
            "--coding-root",
            project.to_str().unwrap(),
            "--coding-checkpoints",
            checkpoints.to_str().unwrap(),
        ]
        .iter()
        .map(|s| s.to_string()),
    )
    .unwrap()
    .expect("not --help");
    let launched = borrild::launch::launch_read_only(opts).await.unwrap();
    assert_eq!(launched.temporary_checkpoints, None);
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(!checkpoints.exists());
    assert!(!db.exists());
    drop(launched);
    std::fs::remove_dir_all(&dir).unwrap();
}
