//! Read behavior of the session-file helpers: missing, corrupt, unnamed entries.

use super::*;

/// `session_file` panics on a missing file: a test must never mistake a
/// deleted file for "the session lists no claims" (#746 Hawk F5).
#[test]
#[should_panic(expected = "unreadable")]
fn session_file_panics_on_a_missing_file() {
    let dir = tempfile::tempdir().unwrap();
    session_file(dir.path());
}

/// `session_file` panics on a corrupt file for the same reason.
#[test]
#[should_panic(expected = "corrupt")]
fn session_file_panics_on_a_corrupt_file() {
    let dir = tempfile::tempdir().unwrap();
    let ns_dir = dir.path().join(".NeuroStrata");
    std::fs::create_dir_all(&ns_dir).unwrap();
    std::fs::write(ns_dir.join("active_session.json"), "{ not json").unwrap();
    session_file(dir.path());
}

/// `session_entry` is the fallible read: an unnamed session is `None`,
/// not a panic.
#[test]
fn session_entry_is_none_for_an_unnamed_session() {
    let dir = tempfile::tempdir().unwrap();
    let ns_dir = dir.path().join(".NeuroStrata");
    std::fs::create_dir_all(&ns_dir).unwrap();
    std::fs::write(
        ns_dir.join("active_session.json"),
        json!({ "sessions": { "ses-a": { "task_id": "t-1" } } }).to_string(),
    )
    .unwrap();
    assert!(session_entry(dir.path(), "ses-b").is_none());
    assert_eq!(
        session_entry(dir.path(), "ses-a").unwrap()["task_id"],
        json!("t-1")
    );
}

/// `session_file_ids` collapses a missing entry and an empty ids list to
/// the same empty Vec, on purpose; `session_entry` keeps them apart
/// (#746 CQ F7).
#[test]
fn session_file_ids_collapses_a_missing_entry_to_empty() {
    let dir = tempfile::tempdir().unwrap();
    let ns_dir = dir.path().join(".NeuroStrata");
    std::fs::create_dir_all(&ns_dir).unwrap();
    std::fs::write(
        ns_dir.join("active_session.json"),
        json!({ "sessions": { "ses-a": { "task_ids": [] } } }).to_string(),
    )
    .unwrap();
    assert!(session_file_ids(dir.path(), "ses-a").is_empty());
    assert!(session_file_ids(dir.path(), "ses-missing").is_empty());
    assert!(session_entry(dir.path(), "ses-a").is_some());
    assert!(session_entry(dir.path(), "ses-missing").is_none());
}
