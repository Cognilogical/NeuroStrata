use super::*;
use crate::store::ladybug::tests::common::PROBE_SOURCE;
use crate::store::ladybug::tests::generations::support::{
    non_cas_publication_crash_child, publication_crash_child, CRASH_CHILD_VAR, CRASH_DB_VAR,
    CRASH_GENERATION_VAR, CRASH_MARKER_VAR, CRASH_PHASE_VAR,
};

/// A process killed during publication must reopen on either the previous
/// generation or the fully committed one -- never zero active generations
/// and never a mix of the two (issue #417).
#[tokio::test]
async fn process_crash_during_publication_recovers_old_or_committed_generation() {
    if std::env::var(CRASH_CHILD_VAR).as_deref() == Ok("1") {
        publication_crash_child().await;
        // Reaching here means the barrier did not fire; the parent sees
        // the child exit without a marker and fails the test.
        return;
    }

    let exe = std::env::current_exe().expect("the test binary has a path");
    // The child is selected by name, derived here where the test is written:
    // `module_path!` resolves in this file, so nesting the test one module
    // deeper needs no edit here. Printed names carry no crate prefix.
    let test_name = format!(
        "{}::{}",
        module_path!()
            .strip_prefix(concat!(env!("CARGO_CRATE_NAME"), "::"))
            .expect("the module path starts with the crate name"),
        stringify!(process_crash_during_publication_recovers_old_or_committed_generation)
    );
    let listed = std::process::Command::new(&exe)
        .arg("--list")
        .output()
        .expect("list the tests in the binary");
    let stdout = String::from_utf8_lossy(&listed.stdout);
    let want = format!("{test_name}: test");
    assert!(
        stdout.lines().any(|line| line == want),
        "the derived name {test_name} must appear in the --list output"
    );
    for phase in [
        "staged",
        "after-delete",
        "after-first-page",
        "precommit",
        "after-flip",
        "postcommit",
    ] {
        let root = tempfile::tempdir().expect("create the crash fixture directory");
        let db = root.path().join("crash.lbug");
        let marker = root.path().join(format!("reached-{phase}"));
        let mut child = std::process::Command::new(&exe)
            .arg("--exact")
            .arg(&test_name)
            .arg("--nocapture")
            .env(CRASH_CHILD_VAR, "1")
            .env(CRASH_PHASE_VAR, phase)
            .env(CRASH_GENERATION_VAR, "2")
            .env(CRASH_MARKER_VAR, &marker)
            .env(CRASH_DB_VAR, &db)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("start the crash child");

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        loop {
            if marker.exists() {
                break;
            }
            if let Some(status) = child.try_wait().expect("wait on the crash child") {
                panic!("the child exited before the {phase} barrier: {status:?}");
            }
            if std::time::Instant::now() >= deadline {
                let _ = child.kill();
                panic!("the child did not reach the {phase} barrier within the deadline");
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }

        child.kill().expect("kill the child at the phase barrier");
        let status = child.wait().expect("reap the killed child");
        assert!(
            !status.success(),
            "the fixture must kill the child, not let it finish: {status:?}"
        );

        let reopened = LadybugStore::for_testing(&db, 4).expect("reopen the store after the crash");
        let active = reopened
            .active_generation("crashprobe", PROBE_SOURCE)
            .await
            .expect("read the recovered active generation");
        let expected = match phase {
            "staged" | "after-delete" | "after-first-page" | "precommit" => 1,
            "after-flip" | "postcommit" => 2,
            other => panic!("unknown crash phase {other}"),
        };
        assert_eq!(
                active, expected,
                "{phase}: the store must recover the previous or the committed generation, never a torn one"
            );
        assert_ne!(
            active, 0,
            "{phase}: recovery must never leave zero active generations"
        );

        let expected_row =
            crate::parser::ingest::generation_scoped_id("crashprobe", active, "src/a.rs");
        assert!(
            reopened
                .get("crashprobe", &expected_row)
                .await
                .expect("read the recovered row")
                .is_some(),
            "{phase}: the whole active generation is present, not a partial one"
        );
        let expected_nodes = if expected == 1 { 1 } else { 2 };
        assert_eq!(
            reopened
                .generation_nodes("crashprobe", active)
                .await
                .expect("list the active generation")
                .len(),
            expected_nodes,
            "{phase}: every row of the recovered generation is present"
        );
        let visible = reopened
            .list("crashprobe", None, None)
            .await
            .expect("list the visible rows");
        assert_eq!(
            visible.len(),
            expected_nodes,
            "{phase}: the visible rows are exactly the recovered generation, not a mix"
        );
        assert!(
            visible.iter().all(|row| {
                crate::parser::ingest::split_scoped_id(&row.id)
                    .is_some_and(|(_, generation, _)| generation == active)
            }),
            "{phase}: every visible row belongs to the active generation"
        );
    }
}

/// The unconditional `publish_generation` path has its own two barriers. A
/// process killed at either must reopen on a whole generation.
#[tokio::test]
async fn process_crash_during_non_cas_publication_recovers_old_or_committed_generation() {
    if std::env::var(CRASH_CHILD_VAR).as_deref() == Ok("1") {
        non_cas_publication_crash_child().await;
        // Reaching here means the barrier did not fire; the parent sees
        // the child exit without a marker and fails the test.
        return;
    }

    let exe = std::env::current_exe().expect("the test binary has a path");
    // The child is selected by name, derived here where the test is written:
    // `module_path!` resolves in this file, so nesting the test one module
    // deeper needs no edit here. Printed names carry no crate prefix.
    let test_name = format!(
        "{}::{}",
        module_path!()
            .strip_prefix(concat!(env!("CARGO_CRATE_NAME"), "::"))
            .expect("the module path starts with the crate name"),
        stringify!(process_crash_during_non_cas_publication_recovers_old_or_committed_generation)
    );
    let listed = std::process::Command::new(&exe)
        .arg("--list")
        .output()
        .expect("list the tests in the binary");
    let stdout = String::from_utf8_lossy(&listed.stdout);
    let want = format!("{test_name}: test");
    assert!(
        stdout.lines().any(|line| line == want),
        "the derived name {test_name} must appear in the --list output"
    );
    for (phase, expected, expected_nodes) in [("staged", 1, 1), ("postcommit", 2, 2)] {
        let root = tempfile::tempdir().expect("create the crash fixture directory");
        let db = root.path().join("crash.lbug");
        let marker = root.path().join(format!("reached-{phase}"));
        let mut child = std::process::Command::new(&exe)
            .arg("--exact")
            .arg(&test_name)
            .arg("--nocapture")
            .env(CRASH_CHILD_VAR, "1")
            .env(CRASH_PHASE_VAR, phase)
            .env(CRASH_GENERATION_VAR, "2")
            .env(CRASH_MARKER_VAR, &marker)
            .env(CRASH_DB_VAR, &db)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("start the crash child");

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while !marker.exists() {
            if let Some(status) = child.try_wait().expect("wait on the crash child") {
                panic!("the child exited before the {phase} barrier: {status:?}");
            }
            if std::time::Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("the child did not reach the {phase} barrier within the deadline");
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        child.kill().expect("kill the child at the phase barrier");
        let status = child.wait().expect("reap the killed child");
        assert!(
            !status.success(),
            "the fixture must kill the child, not let it finish: {status:?}"
        );

        let reopened = LadybugStore::for_testing(&db, 4).expect("reopen the store after the crash");
        let active = reopened
            .active_generation("crashprobe", PROBE_SOURCE)
            .await
            .expect("read the recovered active generation");
        assert_eq!(active, expected, "{phase}: wrong recovered generation");
        let visible = reopened
            .list("crashprobe", None, None)
            .await
            .expect("list the visible rows");
        assert_eq!(
            visible.len(),
            expected_nodes,
            "{phase}: the visible rows are exactly the recovered generation"
        );
        assert!(
            visible.iter().all(|row| {
                crate::parser::ingest::split_scoped_id(&row.id)
                    .is_some_and(|(_, generation, _)| generation == active)
            }),
            "{phase}: every visible row belongs to the active generation"
        );
    }
}
