use super::*;

const MIB: u64 = 1024 * 1024;

fn limits(pool: Option<u64>, cap: Option<u64>) -> (StoreLimits, Vec<String>) {
    resolve_store_limits(pool, cap, None, None)
}

#[test]
fn the_environment_wins_over_the_config() {
    let (resolved, notes) = resolve_store_limits(
        Some(512 * MIB),
        Some(1024 * MIB),
        Some("805306368"),
        Some("2147483648"),
    );
    assert_eq!(resolved.buffer_pool_bytes, 768 * MIB);
    assert_eq!(resolved.max_db_bytes, 2048 * MIB);
    assert!(notes.is_empty(), "{notes:?}");

    let (resolved, notes) =
        resolve_store_limits(Some(512 * MIB), None, Some(" 671088640 "), Some(""));
    assert_eq!(resolved.buffer_pool_bytes, 640 * MIB);
    assert_eq!(resolved.max_db_bytes, 0);
    assert!(notes.is_empty(), "{notes:?}");
}

#[test]
fn an_unparseable_environment_value_falls_back_to_the_config() {
    let (resolved, notes) = resolve_store_limits(
        Some(512 * MIB),
        Some(1024 * MIB),
        Some("lots"),
        Some("2GiB"),
    );
    assert_eq!(resolved.buffer_pool_bytes, 512 * MIB);
    assert_eq!(resolved.max_db_bytes, 1024 * MIB);
    assert!(
        notes
            .iter()
            .any(|n| n.contains("NEUROSTRATA_BUFFER_POOL_BYTES")),
        "{notes:?}"
    );
    assert!(
        notes.iter().any(|n| n.contains("NEUROSTRATA_MAX_DB_BYTES")),
        "{notes:?}"
    );
}

#[test]
fn zero_means_no_cap_and_the_default_pool_is_bytes() {
    let (resolved, notes) = limits(None, None);
    assert_eq!(resolved.buffer_pool_bytes, DEFAULT_BUFFER_POOL_BYTES);
    assert_eq!(DEFAULT_BUFFER_POOL_BYTES, 384 * MIB);
    assert_eq!(resolved.max_db_bytes, 0);
    assert!(notes.is_empty(), "{notes:?}");

    let (resolved, notes) =
        resolve_store_limits(Some(1024 * MIB), Some(1024 * MIB), Some("0"), Some("0"));
    assert_eq!(
        resolved.buffer_pool_bytes, 0,
        "0 hands the pool to the engine"
    );
    assert_eq!(resolved.max_db_bytes, 0, "0 means no cap");
    assert!(notes.is_empty(), "{notes:?}");
}

#[test]
fn a_pool_below_the_floor_is_raised_and_said_so() {
    let (resolved, notes) = limits(Some(64 * MIB), None);
    assert_eq!(resolved.buffer_pool_bytes, MIN_BUFFER_POOL_BYTES);
    assert_eq!(MIN_BUFFER_POOL_BYTES, 128 * MIB);
    assert!(notes.iter().any(|n| n.contains("floor")), "{notes:?}");

    let (resolved, notes) = limits(Some(MIN_BUFFER_POOL_BYTES), None);
    assert_eq!(resolved.buffer_pool_bytes, MIN_BUFFER_POOL_BYTES);
    assert!(notes.is_empty(), "{notes:?}");
}

#[test]
fn an_older_config_without_the_key_gets_the_default() {
    let config: crate::config::Config = serde_json::from_str(r#"{"db_path":"test.db"}"#).unwrap();
    assert_eq!(config.store, crate::config::StoreConfig::default());
    let (resolved, _) = limits(config.store.buffer_pool_bytes, config.store.max_db_bytes);
    assert_eq!(resolved.buffer_pool_bytes, DEFAULT_BUFFER_POOL_BYTES);
    assert_eq!(resolved.max_db_bytes, 0);
}

#[test]
fn a_full_pool_error_names_the_setting_and_other_errors_pass_through() {
    let full = anyhow::anyhow!(
            "Buffer manager exception: Unable to allocate memory! The buffer pool is full and no memory could be freed!"
        );
    let text = explain_engine_error(full).to_string();
    assert!(text.contains("The buffer pool is full"), "{text}");
    assert!(text.contains("store.buffer_pool_bytes"), "{text}");
    assert!(text.contains("NEUROSTRATA_BUFFER_POOL_BYTES"), "{text}");

    let other = explain_engine_error(anyhow::anyhow!("Parser exception: nope")).to_string();
    assert_eq!(other, "Parser exception: nope");
}

/// Owner ruling 2026-11-27 (#414): the megabyte variable is not a setting.
/// It is rejected with the exact byte replacement and cannot size the pool;
/// the byte-denominated path keeps working.
#[test]
fn a_legacy_megabyte_env_value_is_rejected_and_never_sets_the_pool() {
    let err = crate::config::legacy_pool_env_error("768");
    assert!(err.contains("NEUROSTRATA_BUFFER_POOL_MB"), "{err}");
    assert!(
        err.contains("NEUROSTRATA_BUFFER_POOL_BYTES=805306368"),
        "{err}"
    );
    assert!(crate::config::reject_legacy_pool_env_at(Some(" 768 ")).is_err());
    assert!(crate::config::reject_legacy_pool_env_at(Some("lots")).is_err());
    assert!(crate::config::reject_legacy_pool_env_at(None).is_ok());
    assert!(crate::config::reject_legacy_pool_env_at(Some("")).is_ok());

    let (limits, notes) = resolve_store_limits(Some(512 * MIB), None, Some("805306368"), None);
    assert_eq!(limits.buffer_pool_bytes, 768 * MIB);
    assert!(notes.is_empty(), "{notes:?}");
}

/// The env-reading wrapper itself is under test here, not only the pure
/// `_at` helper: if `reject_legacy_pool_env` stopped reading
/// `NEUROSTRATA_BUFFER_POOL_MB` or stopped forwarding its value, the
/// assertions below fail.
#[test]
fn the_legacy_env_lookup_itself_rejects_a_set_megabyte_value() {
    // The variable is process-wide and every store open checks it, so it is
    // set only in child copies of this test binary, never in this process.
    const CHILD: &str = "NEUROSTRATA_TEST_LEGACY_ENV_CHILD";
    match std::env::var(CHILD).as_deref() {
        Ok("unset") => {
            assert!(
                crate::config::reject_legacy_pool_env().is_ok(),
                "an unset legacy variable is not an error"
            );
            return;
        }
        Ok("set") => {
            let err = crate::config::reject_legacy_pool_env()
                .expect_err("the real env lookup must reject a set megabyte value");
            assert!(
                err.to_string()
                    .contains("NEUROSTRATA_BUFFER_POOL_BYTES=805306368"),
                "{err}"
            );
            return;
        }
        _ => {}
    }
    let exe = std::env::current_exe().expect("the test binary");
    for mode in ["unset", "set"] {
        let mut child = std::process::Command::new(&exe);
        child
            .args([
                "--exact",
                "store::ladybug::store_limits_tests::the_legacy_env_lookup_itself_rejects_a_set_megabyte_value",
                "--test-threads=1",
            ])
            .env(CHILD, mode)
            .env_remove("NEUROSTRATA_BUFFER_POOL_MB");
        if mode == "set" {
            child.env("NEUROSTRATA_BUFFER_POOL_MB", "768");
        }
        let out = child.output().expect("run the child test");
        let said = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && said.contains("1 passed"),
            "the {mode} child must run this test and pass: {said}{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

/// PR #453 review: assert the value that reaches the engine, not just the
/// pure backstop helper. `SystemConfig` has no getters, so its Debug form
/// is the observable surface of the config passed to `Database`.
#[test]
fn with_limits_on_installs_the_backstop_and_pool_in_the_engine_config() {
    let limits = StoreLimits {
        buffer_pool_bytes: 512 * MIB,
        max_db_bytes: 20 * MIB,
    };
    let cfg = with_limits_on(SystemConfig::default(), limits, 24 * MIB);
    let shown = format!("{cfg:?}");
    // lbug 0.23.1's SystemConfig Debug renders each field as an
    // Option (`Some(..)`); the values asserted are unchanged.
    assert!(
        shown.contains(&format!("max_db_size: Some({})", 32 * MIB)),
        "the engine must receive the computed backstop: {shown}"
    );
    assert!(
        shown.contains(&format!("buffer_pool_size: Some({})", 512 * MIB)),
        "the engine must receive the resolved pool: {shown}"
    );
}

/// Only a config file that is not there means defaults. A config that reads
/// gives its limits, and any other read failure (bad JSON, a folder where the
/// file should be) refuses the open.
#[test]
fn only_a_missing_config_file_means_defaults() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    assert_eq!(store_limits_from(&path), (None, None), "missing file");

    std::fs::write(
        &path,
        r#"{"db_path":"test.db","store":{"buffer_pool_bytes":536870912,"max_db_bytes":1073741824}}"#,
    )
    .unwrap();
    assert_eq!(
        store_limits_from(&path),
        (Some(512 * MIB), Some(1024 * MIB)),
        "readable config"
    );

    std::fs::write(&path, b"{ not json").unwrap();
    let malformed = refusal(|| store_limits_from(&path));
    assert!(
        malformed.contains("could not read") && malformed.contains("line 1"),
        "a malformed config must refuse as unparsable: {malformed}"
    );

    let folder = refusal(|| store_limits_from(dir.path()));
    assert!(
        folder.contains("could not read") && folder.contains("Could not read config"),
        "a folder at the config path must refuse as unreadable: {folder}"
    );
}

/// The panic message of `f`, which must panic.
fn refusal(f: impl FnOnce() -> (Option<u64>, Option<u64>) + std::panic::UnwindSafe) -> String {
    let payload = std::panic::catch_unwind(f).expect_err("the store open must refuse");
    payload
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| payload.downcast_ref::<&str>().map(|s| s.to_string()))
        .unwrap_or_default()
}
