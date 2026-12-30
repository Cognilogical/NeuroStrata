//! A claim for another worktree signs a taskless session proof into the
//! folder the session runs in, so its compaction and end pass the gate.

use super::*;

fn ensure_test_credential_tokens() {
    super::super::super::tests::ensure_test_credential_tokens();
}

/// A linked worktree of the fixture's checkout, as a session claims a
/// task for: its session file is the worktree's, not the checkout's.
fn side_worktree(f: &Fixture) -> String {
    let worktree = f.repo.path().join("side-worktree");
    git(
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "side",
            &worktree.to_string_lossy(),
        ],
        f.repo.path(),
    );
    worktree.to_string_lossy().into_owned()
}

/// `session` claims a new task for `worktree` from the folder it runs
/// in (`cwd`, as the stdio proxy stamps it). Returns the task id.
async fn claim_for_worktree(f: &Fixture, session: &str, worktree: &str) -> String {
    ensure_test_credential_tokens();
    let emb: Arc<dyn Embedder> = Arc::new(StubEmbedder);
    let created = super::super::super::handle_task_create(
        json!({ "namespace": NS, "title": format!("work of {session}") }),
        emb,
        f.store.clone(),
    )
    .await;
    let id = serde_json::from_str::<Value>(&created).expect("create reply")["id"]
        .as_str()
        .expect("id")
        .to_string();
    let reply = super::super::super::handle_task_claim(
        json!({
            "namespace": NS, "id": id, "session_id": session,
            "worktree": worktree, "cwd": f.root(),
        }),
        f.store.clone(),
    )
    .await;
    assert!(!reply.starts_with("ERROR"), "{reply}");
    id
}

/// A session that claimed its task for another worktree keeps its
/// handoff note when it compacts in the folder it runs in: the claim
/// signed the session there too. Both rows of the #847 probe: no session
/// file in that folder, and one that does not name the session.
#[tokio::test]
async fn a_compaction_keeps_its_note_when_the_claim_is_for_another_worktree() {
    for with_file in [false, true] {
        let f = fixture().await;
        let wt = side_worktree(&f);
        if with_file {
            let dir = f.repo.path().join(".NeuroStrata");
            std::fs::create_dir_all(&dir).unwrap();
            let body = json!({ "namespace": NS, "sessions": {} }).to_string();
            std::fs::write(dir.join("active_session.json"), body).unwrap();
        }
        let id = claim_for_worktree(&f, "ses-a", &wt).await;
        let now = chrono::Utc::now().timestamp();
        let reply = send(&f, "local-user", event("compact", "ses-a", &f.root()), now).await;
        assert_eq!(reply["skipped"], Value::Null, "file={with_file}: {reply}");
        assert!(
            notes(&task_of(&f.store, &id).await)
                .iter()
                .any(|n| n.starts_with("handoff (compact")),
            "file={with_file}: the compaction note is kept"
        );
    }
}

/// Its end report from that folder ends the claim, so the session that
/// replaces it at `/clear` takes it over. The ended session's proof
/// goes at the folder's next refresh (the new session's snapshot).
#[tokio::test]
async fn an_end_ends_a_claim_for_another_worktree_for_the_clear_handover() {
    let f = fixture().await;
    let wt = side_worktree(&f);
    // Claimed under the principal that reports the end and the start, as a
    // plugin does: the handover signs the new session only for it.
    let id = crate::server::with_authenticated_principal(
        "local-user",
        claim_for_worktree(&f, "ses-a", &wt),
    )
    .await;
    let now = chrono::Utc::now().timestamp();
    let ended = send(&f, "local-user", event("end", "ses-a", &f.root()), now).await;
    assert_eq!(ended["skipped"], Value::Null, "{ended}");
    assert!(claim_of(&f.store, &id).await.ended.is_some(), "{ended}");
    let mut start = event("start", "ses-b", &f.root());
    start["replaces"] = json!("ses-a");
    start["replaced_ended"] = json!(true);
    send(&f, "local-user", start, now + 1).await;
    assert_eq!(claim_of(&f.store, &id).await.holder.session_id, "ses-b");
    let root = std::path::PathBuf::from(f.root());
    super::super::super::refresh_active_session_file(&f.store, &root, NS, &[], None, None).await;
    let file = session_file(f.repo.path());
    assert!(file["sessions"].get("ses-a").is_none(), "{file}");
    // The handover signs the new session in the folder too, so its own
    // compaction and end from here pass, and the end ends the claim.
    let compact = send(
        &f,
        "local-user",
        event("compact", "ses-b", &f.root()),
        now + 2,
    )
    .await;
    assert_eq!(compact["skipped"], Value::Null, "{compact}");
    let end = send(&f, "local-user", event("end", "ses-b", &f.root()), now + 3).await;
    assert_eq!(end["skipped"], Value::Null, "{end}");
    let c = claim_of(&f.store, &id).await;
    assert!(c.holder.session_id == "ses-b" && c.ended.is_some(), "{end}");
}

/// A taskless entry the daemon did not sign is never signed by a
/// refresh, even for a session that holds a live claim: a folder writer
/// cannot plant the proof. End and Compact from that folder stay refused.
#[tokio::test]
async fn a_refresh_never_signs_a_planted_taskless_entry() {
    let f = fixture().await;
    let wt = side_worktree(&f);
    claim_for_worktree(&f, "ses-a", &wt).await;
    let path = active_session_path(f.repo.path());
    let root = std::path::PathBuf::from(f.root());
    // Marked as a proof, with the verify key readable: an attestation that
    // is missing, malformed, made up, minted for another folder or minted
    // for another session is no proof, so the mark alone keeps nothing.
    let now = chrono::Utc::now().timestamp();
    let here = super::super::super::session_attestation_canonical_root(f.repo.path());
    let there = super::super::super::session_attestation_canonical_root(Path::new(&wt));
    let other_folder =
        super::super::super::session_attestation_at(NS, "ses-a", &there, now).unwrap();
    let other_session =
        super::super::super::session_attestation_at(NS, "ses-z", &here, now).unwrap();
    let made_up = format!("{now}.{}", "0".repeat(64));
    // An old stamp, none, and one that does not parse: each is removed,
    // not kept unsigned behind the timestamp guard.
    for planted in [
        json!({ "updated_at": 0 }),
        json!({}),
        json!({ "updated_at": "not a time" }),
        json!({ "updated_at": 4_102_444_800_000_i64 }),
        json!({ "updated_at": 1, "proof": true }),
        json!({ "updated_at": 1, "proof": true, "attestation": "not an attestation" }),
        json!({ "updated_at": 1, "proof": true, "attestation": made_up }),
        json!({ "updated_at": 1, "proof": true, "attestation": other_folder }),
        json!({ "updated_at": 1, "proof": true, "attestation": other_session }),
    ] {
        let mut file = session_file(f.repo.path());
        file["sessions"]["ses-a"] = planted.clone();
        std::fs::write(&path, file.to_string()).unwrap();
        super::super::super::refresh_active_session_file(&f.store, &root, NS, &[], None, None)
            .await;
        let file = session_file(f.repo.path());
        assert!(
            file.get("sessions").and_then(|m| m.get("ses-a")).is_none(),
            "{planted}: {file}"
        );
        let now = chrono::Utc::now().timestamp();
        for kind in ["compact", "end"] {
            let reply = send(&f, "local-user", event(kind, "ses-a", &f.root()), now).await;
            assert_eq!(
                reply["skipped"],
                json!("caller is not authorized for this session event"),
                "{planted} {kind}: {reply}"
            );
        }
    }
}

/// The daemon's own taskless proof is renewed by a refresh after its
/// attestation expired, while the session holds its claim: authentic,
/// not fresh, is what a refresh asks of it.
#[tokio::test]
async fn a_refresh_renews_an_expired_proof_while_the_claim_is_held() {
    let f = fixture().await;
    let wt = side_worktree(&f);
    claim_for_worktree(&f, "ses-a", &wt).await;
    let path = active_session_path(f.repo.path());
    let canonical = super::super::super::session_attestation_canonical_root(f.repo.path());
    let aged =
        chrono::Utc::now().timestamp() - super::super::super::SESSION_ATTESTATION_TTL_SECS - 10;
    let old = super::super::super::session_attestation_at(NS, "ses-a", &canonical, aged).unwrap();
    let mut file = session_file(f.repo.path());
    file["sessions"]["ses-a"] = json!({ "attestation": old, "updated_at": 1, "proof": true });
    std::fs::write(&path, file.to_string()).unwrap();
    let root = std::path::PathBuf::from(f.root());
    super::super::super::refresh_active_session_file(&f.store, &root, NS, &[], None, None).await;
    let file = session_file(f.repo.path());
    let renewed = file["sessions"]["ses-a"]["attestation"].clone();
    assert!(renewed.is_string() && renewed != json!(old), "{file}");
    let now = chrono::Utc::now().timestamp();
    let reply = send(&f, "local-user", event("compact", "ses-a", &f.root()), now).await;
    assert_eq!(reply["skipped"], Value::Null, "{reply}");
}

/// A session that ended keeps its proof while its own ended claim may
/// still be revived, so after a resume revives it, its compaction from
/// its folder passes.
#[tokio::test]
async fn a_resumed_session_keeps_its_proof_until_it_revives() {
    let f = fixture().await;
    let wt = side_worktree(&f);
    let id = claim_for_worktree(&f, "ses-a", &wt).await;
    let now = chrono::Utc::now().timestamp();
    let ended = send(&f, "local-user", event("end", "ses-a", &f.root()), now).await;
    assert_eq!(ended["skipped"], Value::Null, "{ended}");
    let root = std::path::PathBuf::from(f.root());
    super::super::super::refresh_active_session_file(&f.store, &root, NS, &[], None, None).await;
    let file = session_file(f.repo.path());
    assert!(
        file["sessions"]["ses-a"]["attestation"].is_string(),
        "{file}"
    );
    let now = chrono::Utc::now().timestamp();
    assert!(
        super::super::super::resolve::renew_seen_at(
            &f.store,
            NS,
            &id,
            "ses-a",
            now,
            Some(&wt),
            claim::ReviveCall::Write,
        )
        .await,
        "the claim revives"
    );
    assert!(claim_of(&f.store, &id).await.ended.is_none());
    let reply = send(&f, "local-user", event("compact", "ses-a", &f.root()), now).await;
    assert_eq!(reply["skipped"], Value::Null, "{reply}");
}

/// A proof written between a refresh's scan and its lock is classified
/// under the lock, not stripped: the session's compaction and end from
/// its folder pass.
#[tokio::test]
async fn a_proof_written_during_a_refresh_keeps_its_signature() {
    let _hook_tests = super::super::super::STALE_READ_HOOK_TESTS.lock().await;
    use std::sync::atomic::{AtomicBool, Ordering};
    let f = fixture().await;
    let wt = side_worktree(&f);
    let id = claim_for_worktree(&f, "ses-a", &wt).await;
    let path = active_session_path(f.repo.path());
    let written = session_file(f.repo.path());
    let mut without = written.clone();
    without["sessions"].as_object_mut().unwrap().remove("ses-a");
    std::fs::write(&path, without.to_string()).unwrap();
    // The claim's write lands after the snapshot scanned the file.
    let me = std::thread::current().id();
    let fired = Arc::new(AtomicBool::new(false));
    let (hook_path, hook_body, hook_fired) = (path.clone(), written.to_string(), fired.clone());
    struct ClearHook;
    impl Drop for ClearHook {
        fn drop(&mut self) {
            *super::super::super::STALE_READ_HOOK
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = None;
        }
    }
    *super::super::super::STALE_READ_HOOK
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = Some(Box::new(move |site| {
        if site == "after-scan"
            && std::thread::current().id() == me
            && !hook_fired.swap(true, Ordering::SeqCst)
        {
            std::fs::write(&hook_path, &hook_body).unwrap();
        }
    }));
    let _clear = ClearHook;
    let root = std::path::PathBuf::from(f.root());
    super::super::super::refresh_active_session_file(&f.store, &root, NS, &[], None, None).await;
    drop(_clear);
    assert!(fired.load(Ordering::SeqCst), "the write landed mid-refresh");
    let file = session_file(f.repo.path());
    assert!(
        file["sessions"]["ses-a"]["attestation"].is_string(),
        "{file}"
    );
    let now = chrono::Utc::now().timestamp();
    let compact = send(&f, "local-user", event("compact", "ses-a", &f.root()), now).await;
    assert_eq!(compact["skipped"], Value::Null, "{compact}");
    let end = send(&f, "local-user", event("end", "ses-a", &f.root()), now + 1).await;
    assert_eq!(end["skipped"], Value::Null, "{end}");
    assert!(claim_of(&f.store, &id).await.ended.is_some());
}

/// A Golden Rules read that fails at `/clear` does not skip the new
/// session's proof in its start folder: its compaction from there passes.
#[tokio::test]
async fn a_failed_rules_read_still_writes_the_handover_proof() {
    let f = fixture().await;
    let wt = side_worktree(&f);
    // Claimed under the principal that reports the end and the start, as a
    // plugin does: the handover signs the new session only for it.
    let id = crate::server::with_authenticated_principal(
        "local-user",
        claim_for_worktree(&f, "ses-a", &wt),
    )
    .await;
    let now = chrono::Utc::now().timestamp();
    let ended = send(&f, "local-user", event("end", "ses-a", &f.root()), now).await;
    assert_eq!(ended["skipped"], Value::Null, "{ended}");
    let flaky: Arc<dyn VectorStore> = Arc::new(FlakyStore {
        inner: f.store.clone(),
        fail_writes: AtomicBool::new(false),
        fail_list: AtomicBool::new(false),
        fail_write_id: std::sync::Mutex::new(None),
        fail_list_global: AtomicBool::new(true),
    });
    let mut start = event("start", "ses-b", &f.root());
    start["replaces"] = json!("ses-a");
    start["replaced_ended"] = json!(true);
    handle_session_event_at(
        SessionEvent::from_json(&start),
        flaky,
        "local-user",
        now + 1,
    )
    .await;
    assert_eq!(claim_of(&f.store, &id).await.holder.session_id, "ses-b");
    let file = session_file(f.repo.path());
    assert!(
        file["sessions"]["ses-b"]["attestation"].is_string(),
        "{file}"
    );
    let compact = send(
        &f,
        "local-user",
        event("compact", "ses-b", &f.root()),
        now + 2,
    )
    .await;
    assert_eq!(compact["ok"], json!(true), "{compact}");
    assert_eq!(compact["skipped"], Value::Null, "{compact}");
    assert!(notes(&task_of(&f.store, &id).await)
        .iter()
        .any(|n| n.starts_with("handoff (compact")));
}

/// A proof a claim for another worktree signs into the session's entry
/// between a snapshot's scan and its lock survives that snapshot, which
/// scanned the entry as a stale local claim: its compaction still passes.
#[tokio::test]
async fn a_proof_signed_during_a_snapshot_survives_it() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let _hook_tests = super::super::super::STALE_READ_HOOK_TESTS.lock().await;
    let f = fixture().await;
    let wt = side_worktree(&f);
    claim_for_worktree(&f, "ses-a", &wt).await;
    // At the scan the entry is a plain claim of a local task that is gone.
    let path = active_session_path(f.repo.path());
    let entry = json!({
        "task_id": "t-gone", "task_ids": ["t-gone"], "status": "in_progress",
        "updated_at": 1
    });
    let mut file = session_file(f.repo.path());
    file["sessions"]["ses-a"] = entry.clone();
    std::fs::write(&path, file.to_string()).unwrap();
    // Between the scan and the lock the proof write signs it, keeping its
    // stamp as it does for an entry that names tasks.
    let canonical = super::super::super::session_attestation_canonical_root(f.repo.path());
    let att = super::super::super::session_attestation(NS, "ses-a", &canonical).unwrap();
    let mut signed = file.clone();
    signed["sessions"]["ses-a"]["attestation"] = json!(att);
    signed["sessions"]["ses-a"]["proof"] = json!(true);
    let me = std::thread::current().id();
    let fired = Arc::new(AtomicBool::new(false));
    let (hook_path, hook_body, hook_fired) = (path.clone(), signed.to_string(), fired.clone());
    struct ClearHook;
    impl Drop for ClearHook {
        fn drop(&mut self) {
            *super::super::super::STALE_READ_HOOK
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = None;
        }
    }
    *super::super::super::STALE_READ_HOOK
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = Some(Box::new(move |site| {
        if site == "after-scan"
            && std::thread::current().id() == me
            && !hook_fired.swap(true, Ordering::SeqCst)
        {
            std::fs::write(&hook_path, &hook_body).unwrap();
        }
    }));
    let _clear = ClearHook;
    let root = std::path::PathBuf::from(f.root());
    super::super::super::refresh_active_session_file(&f.store, &root, NS, &[], None, None).await;
    drop(_clear);
    assert!(
        fired.load(Ordering::SeqCst),
        "the proof landed mid-snapshot"
    );
    let file = session_file(f.repo.path());
    let kept = &file["sessions"]["ses-a"];
    assert!(kept.get("task_id").is_none(), "{file}");
    assert_eq!(kept["attestation"], json!(att), "{file}");
    let now = chrono::Utc::now().timestamp();
    let reply = send(&f, "local-user", event("compact", "ses-a", &f.root()), now).await;
    assert_eq!(reply["ok"], json!(true), "{reply}");
    assert_eq!(reply["skipped"], Value::Null, "{reply}");
}

/// `after-scan` hook test helper: writes `body` to `path` once, on this
/// thread, between a refresh's scan and its lock.
fn write_after_scan(path: std::path::PathBuf, body: String) -> AfterScanHook {
    use std::sync::atomic::{AtomicBool, Ordering};
    let me = std::thread::current().id();
    let fired = Arc::new(AtomicBool::new(false));
    let hook_fired = fired.clone();
    *super::super::super::STALE_READ_HOOK
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = Some(Box::new(move |site| {
        if site == "after-scan"
            && std::thread::current().id() == me
            && !hook_fired.swap(true, Ordering::SeqCst)
        {
            std::fs::write(&path, &body).unwrap();
        }
    }));
    AfterScanHook(fired)
}

struct AfterScanHook(Arc<AtomicBool>);

impl AfterScanHook {
    fn fired(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

impl Drop for AfterScanHook {
    fn drop(&mut self) {
        *super::super::super::STALE_READ_HOOK
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
    }
}

/// A proof that was already signed when a snapshot scanned it (for a
/// session the scan found holding no claim), and that a claim elsewhere
/// signs again before the snapshot's lock, survives the snapshot with the
/// new signature.
#[tokio::test]
async fn a_proof_signed_again_during_a_snapshot_survives_it() {
    let _hook_tests = super::super::super::STALE_READ_HOOK_TESTS.lock().await;
    ensure_test_credential_tokens();
    let f = fixture().await;
    let path = active_session_path(f.repo.path());
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let canonical = super::super::super::session_attestation_canonical_root(f.repo.path());
    let aged = chrono::Utc::now().timestamp() - 600;
    let old = super::super::super::session_attestation_at(NS, "ses-a", &canonical, aged).unwrap();
    let file = json!({
        "namespace": NS,
        "sessions": { "ses-a": {
            "task_id": "t-gone", "task_ids": ["t-gone"], "status": "in_progress",
            "updated_at": 1, "proof": true, "attestation": old
        } }
    });
    std::fs::write(&path, file.to_string()).unwrap();
    let fresh = super::super::super::session_attestation(NS, "ses-a", &canonical).unwrap();
    let mut signed = file.clone();
    signed["sessions"]["ses-a"]["attestation"] = json!(fresh);
    let hook = write_after_scan(path.clone(), signed.to_string());
    let root = std::path::PathBuf::from(f.root());
    super::super::super::refresh_active_session_file(&f.store, &root, NS, &[], None, None).await;
    assert!(hook.fired(), "the proof was signed again mid-snapshot");
    drop(hook);
    let file = session_file(f.repo.path());
    let kept = &file["sessions"]["ses-a"];
    assert!(kept.get("task_id").is_none(), "{file}");
    assert_eq!(kept["attestation"], json!(fresh), "{file}");
}

/// A scanned session's proof replaced by an unsigned taskless entry
/// before the snapshot's lock is dropped, not kept without a signature.
#[tokio::test]
async fn an_unsigned_replacement_of_a_scanned_proof_is_dropped() {
    let _hook_tests = super::super::super::STALE_READ_HOOK_TESTS.lock().await;
    let f = fixture().await;
    let wt = side_worktree(&f);
    claim_for_worktree(&f, "ses-a", &wt).await;
    let path = active_session_path(f.repo.path());
    let mut planted = session_file(f.repo.path());
    planted["sessions"]["ses-a"] = json!({});
    let hook = write_after_scan(path.clone(), planted.to_string());
    let root = std::path::PathBuf::from(f.root());
    super::super::super::refresh_active_session_file(&f.store, &root, NS, &[], None, None).await;
    assert!(hook.fired(), "the entry was replaced mid-snapshot");
    drop(hook);
    let file = session_file(f.repo.path());
    assert!(file["sessions"].get("ses-a").is_none(), "{file}");
}

/// An unsigned taskless entry planted between a refresh's scan and its
/// lock is dropped by that refresh, as one planted earlier would be.
#[tokio::test]
async fn an_entry_planted_during_a_refresh_is_dropped() {
    let _hook_tests = super::super::super::STALE_READ_HOOK_TESTS.lock().await;
    use std::sync::atomic::{AtomicBool, Ordering};
    let f = fixture().await;
    let wt = side_worktree(&f);
    claim_for_worktree(&f, "ses-a", &wt).await;
    let path = active_session_path(f.repo.path());
    let mut planted = session_file(f.repo.path());
    planted["sessions"]["ses-x"] = json!({});
    let me = std::thread::current().id();
    let fired = Arc::new(AtomicBool::new(false));
    let (hook_path, hook_body, hook_fired) = (path.clone(), planted.to_string(), fired.clone());
    struct ClearHook;
    impl Drop for ClearHook {
        fn drop(&mut self) {
            *super::super::super::STALE_READ_HOOK
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = None;
        }
    }
    *super::super::super::STALE_READ_HOOK
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = Some(Box::new(move |site| {
        if site == "after-scan"
            && std::thread::current().id() == me
            && !hook_fired.swap(true, Ordering::SeqCst)
        {
            std::fs::write(&hook_path, &hook_body).unwrap();
        }
    }));
    let _clear = ClearHook;
    let root = std::path::PathBuf::from(f.root());
    super::super::super::refresh_active_session_file(&f.store, &root, NS, &[], None, None).await;
    drop(_clear);
    assert!(fired.load(Ordering::SeqCst), "the entry landed mid-refresh");
    let file = session_file(f.repo.path());
    assert!(file["sessions"].get("ses-x").is_none(), "{file}");
    assert!(
        file["sessions"]["ses-a"]["attestation"].is_string(),
        "{file}"
    );
}

/// The handover's proof stands for any moved claim still held: the first
/// one finishing before the write does not leave the session without it.
#[tokio::test]
async fn the_handover_proof_uses_a_moved_claim_that_is_still_held() {
    ensure_test_credential_tokens();
    let f = fixture().await;
    let wt = side_worktree(&f);
    seed(&f.store, "t-1", ("ses-b", None), &wt, NOW).await;
    seed(&f.store, "t-2", ("ses-b", None), &wt, NOW).await;
    // t-1 finishes between the handover and the proof.
    let (mut task, vector) = load_task(&f.store, NS, "t-1").await.unwrap();
    task_obj_mut(&mut task.payload).insert("status".into(), json!("done"));
    save_task(&f.store, NS, "t-1", vector, task.payload)
        .await
        .unwrap();
    assert!(
        super::super::super::write_session_proof(
            &f.store,
            f.repo.path(),
            NS,
            &["t-1", "t-2"],
            "ses-b"
        )
        .await
    );
    let file = session_file(f.repo.path());
    assert!(
        file["sessions"]["ses-b"]["attestation"].is_string(),
        "{file}"
    );
}

/// The session's signed entry for a task it holds in the start folder is
/// no proof: it goes when that task is released. A handover whose first
/// moved claim finished before the write still signs the proof for the
/// next one, instead of stopping at that entry.
#[cfg(test)]
#[tokio::test]
async fn a_local_task_entry_does_not_stand_in_for_the_handover_proof() {
    ensure_test_credential_tokens();
    let f = fixture().await;
    let wt = side_worktree(&f);
    seed(&f.store, "t-local", ("ses-b", None), &f.root(), NOW).await;
    seed(&f.store, "t-1", ("ses-b", None), &wt, NOW).await;
    seed(&f.store, "t-2", ("ses-b", None), &wt, NOW).await;
    let canonical = super::super::super::session_attestation_canonical_root(f.repo.path());
    let att = super::super::super::session_attestation(NS, "ses-b", &canonical).unwrap();
    let path = active_session_path(f.repo.path());
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        &path,
        json!({
            "namespace": NS,
            "sessions": { "ses-b": {
                "task_id": "t-local", "status": "in_progress",
                "updated_at": 1, "attestation": att
            } }
        })
        .to_string(),
    )
    .unwrap();
    // t-1 finishes between the handover and the proof.
    let (mut task, vector) = load_task(&f.store, NS, "t-1").await.unwrap();
    task_obj_mut(&mut task.payload).insert("status".into(), json!("done"));
    save_task(&f.store, NS, "t-1", vector, task.payload)
        .await
        .unwrap();
    assert!(
        super::super::super::write_session_proof(
            &f.store,
            f.repo.path(),
            NS,
            &["t-1", "t-2"],
            "ses-b"
        )
        .await
    );
    let file = session_file(f.repo.path());
    assert_eq!(file["sessions"]["ses-b"]["proof"], json!(true), "{file}");
}

/// A session file in the caller's folder that cannot be read is left
/// byte for byte: the proof is skipped, not written over it.
#[tokio::test]
async fn a_malformed_session_file_is_left_as_it_is() {
    let f = fixture().await;
    let wt = side_worktree(&f);
    let dir = f.repo.path().join(".NeuroStrata");
    std::fs::create_dir_all(&dir).unwrap();
    let variants: [(&str, &[u8]); 3] = [
        ("ses-a", b"{ \"namespace\": \"LifecycleNs\", not json"),
        ("ses-c", b"{\"namespace\":42,\"sessions\":{}}"),
        (
            "ses-b",
            b"{\"namespace\":\"LifecycleNs\",\"sessions\":[{\"session_id\":\"x\"}]}",
        ),
    ];
    for (session, bytes) in variants {
        std::fs::write(dir.join("active_session.json"), bytes).unwrap();
        claim_for_worktree(&f, session, &wt).await;
        assert_eq!(
            std::fs::read(dir.join("active_session.json")).unwrap(),
            bytes
        );
    }
}

/// A session id is no credential: another principal that repeats a live
/// holder's claim with another folder as `cwd` gets no proof signed
/// there, and an anonymous end from there stays refused.
#[cfg(test)]
#[tokio::test]
async fn a_repeat_claim_by_another_principal_signs_no_new_folder() {
    ensure_test_credential_tokens();
    let f = fixture().await;
    let wt = side_worktree(&f);
    let other = f.repo.path().join("other-worktree");
    git(
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "other",
            &other.to_string_lossy(),
        ],
        f.repo.path(),
    );
    let emb: Arc<dyn Embedder> = Arc::new(StubEmbedder);
    let created = super::super::super::handle_task_create(
        json!({ "namespace": NS, "title": "alice's work" }),
        emb,
        f.store.clone(),
    )
    .await;
    let id = serde_json::from_str::<Value>(&created).expect("create reply")["id"]
        .as_str()
        .expect("id")
        .to_string();
    let claim = |cwd: String| json!({ "namespace": NS, "id": id, "session_id": "ses-a", "worktree": wt, "cwd": cwd });
    let first = crate::server::with_authenticated_principal(
        "alice",
        super::super::super::handle_task_claim(claim(f.root()), f.store.clone()),
    )
    .await;
    assert!(!first.starts_with("ERROR"), "{first}");
    let repeat = crate::server::with_authenticated_principal(
        "mallory",
        super::super::super::handle_task_claim(
            claim(other.to_string_lossy().into_owned()),
            f.store.clone(),
        ),
    )
    .await;
    assert!(!repeat.starts_with("ERROR"), "{repeat}");
    let signed = std::fs::read_to_string(active_session_path(&other))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .is_some_and(|v| v["sessions"]["ses-a"]["attestation"].is_string());
    assert!(
        !signed,
        "another principal got ses-a signed into another folder"
    );
    let now = chrono::Utc::now().timestamp();
    let folder = other.to_string_lossy().into_owned();
    let reply = send(&f, "anonymous", event("end", "ses-a", &folder), now).await;
    assert_eq!(
        reply["skipped"],
        json!("caller is not authorized for this session event"),
        "{reply}"
    );
}

/// A claim taken through `task_update` after another principal's claim
/// was released does not inherit that principal: the earlier principal
/// repeating the new holder's claim gets no folder signed.
#[cfg(test)]
#[tokio::test]
async fn a_released_claims_principal_does_not_carry_to_the_next_claim() {
    ensure_test_credential_tokens();
    let f = fixture().await;
    let wt = side_worktree(&f);
    let other = f.repo.path().join("other-worktree");
    git(
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "other",
            &other.to_string_lossy(),
        ],
        f.repo.path(),
    );
    let id =
        crate::server::with_authenticated_principal("alice", claim_for_worktree(&f, "ses-a", &wt))
            .await;
    let alice_record = task_value(&load_task(&f.store, NS, &id).await.unwrap().0)
        [super::super::super::CLAIM_PRINCIPAL_KEY]
        .clone();
    assert_eq!(alice_record["principal"], json!("alice"), "{alice_record}");
    let emb: Arc<dyn Embedder> = Arc::new(StubEmbedder);
    let update = |session: &str, status: &str| json!({ "namespace": NS, "id": id, "session_id": session, "status": status, "worktree": wt });
    let released = super::super::super::handle_task_update(
        update("ses-a", "open"),
        emb.clone(),
        f.store.clone(),
    )
    .await;
    assert!(!released.starts_with("ERROR"), "{released}");
    let taken = crate::server::with_authenticated_principal(
        "bob",
        super::super::super::handle_task_update(
            update("ses-b", "in_progress"),
            emb,
            f.store.clone(),
        ),
    )
    .await;
    assert!(!taken.starts_with("ERROR"), "{taken}");
    assert_eq!(claim_of(&f.store, &id).await.holder.session_id, "ses-b");
    // The row carries alice's record of the earlier cycle again, as after
    // a claim route that does not write one: only the cycle binding
    // (session and claimed_at) refuses it.
    let (mut task, vector) = load_task(&f.store, NS, &id).await.unwrap();
    task_obj_mut(&mut task.payload).insert(
        super::super::super::CLAIM_PRINCIPAL_KEY.into(),
        alice_record,
    );
    save_task(&f.store, NS, &id, vector, task.payload)
        .await
        .unwrap();
    let repeat = crate::server::with_authenticated_principal(
        "alice",
        super::super::super::handle_task_claim(
            json!({
                "namespace": NS, "id": id, "session_id": "ses-b",
                "worktree": wt, "cwd": other.to_string_lossy(),
            }),
            f.store.clone(),
        ),
    )
    .await;
    assert!(!repeat.starts_with("ERROR"), "{repeat}");
    let signed = std::fs::read_to_string(active_session_path(&other))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .is_some_and(|v| v["sessions"]["ses-b"]["attestation"].is_string());
    assert!(
        !signed,
        "the released claim's principal signed ses-b into another folder"
    );
}

/// A repeat claim that names only its `cwd` keeps the task in the
/// worktree the claim is recorded in; the cwd folder stays taskless.
#[cfg(test)]
#[tokio::test]
async fn a_repeat_claim_without_a_worktree_keeps_the_task_in_its_worktree() {
    let f = fixture().await;
    let wt = side_worktree(&f);
    let id = claim_for_worktree(&f, "ses-a", &wt).await;
    let reply = super::super::super::handle_task_claim(
        json!({ "namespace": NS, "id": id, "session_id": "ses-a", "cwd": f.root() }),
        f.store.clone(),
    )
    .await;
    assert!(!reply.starts_with("ERROR"), "{reply}");
    let here = session_file(f.repo.path());
    let entry = &here["sessions"]["ses-a"];
    assert!(
        here.get("task_id").is_none()
            && entry.get("task_id").is_none()
            && entry["attestation"].is_string(),
        "{here}"
    );
    assert_eq!(session_file(Path::new(&wt))["task_id"], json!(id));
}

/// An unreadable verify key is no evidence: the refresh's scan reads the
/// proof as unverified and keeps it as it is, and once the key is back the
/// session's compaction passes. The flag is thread-local and the persist step
/// runs on a blocking thread, so this covers the scan only;
/// `persist_keeps_a_taskless_proof_it_cannot_verify_under_the_lock` covers
/// the keep under the lock.
#[tokio::test]
async fn a_refresh_scan_keeps_a_proof_it_cannot_verify() {
    let f = fixture().await;
    let wt = side_worktree(&f);
    claim_for_worktree(&f, "ses-a", &wt).await;
    let before = session_file(f.repo.path())["sessions"]["ses-a"]["attestation"].clone();
    assert!(before.is_string());
    let root = std::path::PathBuf::from(f.root());
    super::super::super::VERIFY_KEY_UNREADABLE.with(|c| c.set(true));
    super::super::super::refresh_active_session_file(&f.store, &root, NS, &[], None, None).await;
    super::super::super::VERIFY_KEY_UNREADABLE.with(|c| c.set(false));
    let file = session_file(f.repo.path());
    assert_eq!(file["sessions"]["ses-a"]["attestation"], before, "{file}");
    let now = chrono::Utc::now().timestamp();
    let reply = send(&f, "local-user", event("compact", "ses-a", &f.root()), now).await;
    assert_eq!(reply["skipped"], Value::Null, "{reply}");
}

/// The daemon's own proof stamped ahead of the clock (the clock went back
/// after it was written) is no evidence either way: a refresh keeps it as
/// it is instead of dropping it for good, so it verifies again once the
/// clock catches up.
#[tokio::test]
async fn a_proof_stamped_ahead_of_the_clock_is_kept() {
    let f = fixture().await;
    let wt = side_worktree(&f);
    claim_for_worktree(&f, "ses-a", &wt).await;
    let path = active_session_path(f.repo.path());
    let canonical = super::super::super::session_attestation_canonical_root(f.repo.path());
    let ahead = chrono::Utc::now().timestamp() + 600;
    let att = super::super::super::session_attestation_at(NS, "ses-a", &canonical, ahead).unwrap();
    let mut file = session_file(f.repo.path());
    file["sessions"]["ses-a"] = json!({ "attestation": att, "updated_at": 1, "proof": true });
    std::fs::write(&path, file.to_string()).unwrap();
    let root = std::path::PathBuf::from(f.root());
    super::super::super::refresh_active_session_file(&f.store, &root, NS, &[], None, None).await;
    let file = session_file(f.repo.path());
    assert_eq!(
        file["sessions"]["ses-a"]["attestation"],
        json!(att),
        "{file}"
    );
    // A forged MAC with the same future stamp is still dropped.
    let mut file = session_file(f.repo.path());
    let forged = format!("{ahead}.{}", "0".repeat(64));
    file["sessions"]["ses-a"] = json!({ "attestation": forged, "updated_at": 1, "proof": true });
    std::fs::write(&path, file.to_string()).unwrap();
    super::super::super::refresh_active_session_file(&f.store, &root, NS, &[], None, None).await;
    let file = session_file(f.repo.path());
    assert!(
        file.get("sessions").and_then(|m| m.get("ses-a")).is_none(),
        "{file}"
    );
}

/// A repeat claim writes the proof again when it is gone.
#[cfg(test)]
#[tokio::test]
async fn a_repeat_claim_writes_the_proof_again() {
    let f = fixture().await;
    let wt = side_worktree(&f);
    let id = claim_for_worktree(&f, "ses-a", &wt).await;
    let path = active_session_path(f.repo.path());
    let mut file = session_file(f.repo.path());
    file["sessions"].as_object_mut().unwrap().remove("ses-a");
    std::fs::write(&path, file.to_string()).unwrap();
    let reply = super::super::super::handle_task_claim(
        json!({
            "namespace": NS, "id": id, "session_id": "ses-a",
            "worktree": wt, "cwd": f.root(),
        }),
        f.store.clone(),
    )
    .await;
    assert!(!reply.starts_with("ERROR"), "{reply}");
    let file = session_file(f.repo.path());
    let entry = &file["sessions"]["ses-a"];
    assert!(
        entry.get("task_id").is_none() && entry["attestation"].is_string(),
        "{file}"
    );
    let now = chrono::Utc::now().timestamp();
    let compact = send(&f, "local-user", event("compact", "ses-a", &f.root()), now).await;
    assert_eq!(compact["skipped"], Value::Null, "{compact}");
}

/// A `cwd` in a folder of another project, or in a folder outside the
/// namespace's checkout, gets no session file.
#[tokio::test]
async fn a_claim_from_a_foreign_folder_writes_no_proof_there() {
    let f = fixture().await;
    let wt = side_worktree(&f);
    let foreign = git_repo();
    crate::root_marker::write_new_marker(
        foreign.path(),
        &crate::root_marker::RootConfig::new("OtherNs"),
    )
    .unwrap();
    let outside = tempfile::tempdir().unwrap();
    for (session, folder) in [("ses-a", foreign.path()), ("ses-b", outside.path())] {
        ensure_test_credential_tokens();
        let emb: Arc<dyn Embedder> = Arc::new(StubEmbedder);
        let created = super::super::super::handle_task_create(
            json!({ "namespace": NS, "title": format!("work of {session}") }),
            emb,
            f.store.clone(),
        )
        .await;
        let id = serde_json::from_str::<Value>(&created).expect("create reply")["id"]
            .as_str()
            .expect("id")
            .to_string();
        let reply = super::super::super::handle_task_claim(
            json!({
                "namespace": NS, "id": id, "session_id": session,
                "worktree": wt, "cwd": folder.to_string_lossy(),
            }),
            f.store.clone(),
        )
        .await;
        assert!(!reply.starts_with("ERROR"), "{reply}");
        assert!(
            !active_session_path(folder).exists(),
            "{} got a session file",
            folder.display()
        );
    }
}

/// A signed entry that names a local task the session no longer holds
/// (its cleanup missed this file) keeps the proof on refresh while the
/// session holds its claim in the other worktree: the task goes.
#[cfg(test)]
#[tokio::test]
async fn a_refresh_keeps_the_proof_when_its_local_task_is_gone() {
    let f = fixture().await;
    let wt = side_worktree(&f);
    let parent = claim_for_worktree(&f, "ses-a", &wt).await;
    let emb: Arc<dyn Embedder> = Arc::new(StubEmbedder);
    let created = super::super::super::handle_task_create(
        json!({ "namespace": NS, "title": "a subtask", "parent_id": parent }),
        emb,
        f.store.clone(),
    )
    .await;
    let sub = serde_json::from_str::<Value>(&created).expect("create reply")["id"]
        .as_str()
        .expect("id")
        .to_string();
    let claimed = super::super::super::handle_task_claim(
        json!({ "namespace": NS, "id": sub, "session_id": "ses-a", "cwd": f.root() }),
        f.store.clone(),
    )
    .await;
    assert!(!claimed.starts_with("ERROR"), "{claimed}");
    // The subtask leaves in_progress without the cleanup touching this file.
    let (mut task, vector) = load_task(&f.store, NS, &sub).await.unwrap();
    task_obj_mut(&mut task.payload).insert("status".into(), json!("open"));
    save_task(&f.store, NS, &sub, vector, task.payload)
        .await
        .unwrap();
    let root = std::path::PathBuf::from(f.root());
    super::super::super::refresh_active_session_file(&f.store, &root, NS, &[], None, None).await;
    let file = session_file(f.repo.path());
    let entry = &file["sessions"]["ses-a"];
    assert!(entry.get("task_id").is_none(), "{file}");
    assert!(entry["attestation"].is_string(), "{file}");
    let now = chrono::Utc::now().timestamp();
    let reply = send(&f, "local-user", event("compact", "ses-a", &f.root()), now).await;
    assert_eq!(reply["skipped"], Value::Null, "{reply}");
}

/// An update that claims an open task for another worktree is a claim
/// route too: the folder it came from gets the session's proof.
#[cfg(test)]
#[tokio::test]
async fn an_update_that_claims_for_another_worktree_signs_its_own_folder() {
    let f = fixture().await;
    let wt = side_worktree(&f);
    ensure_test_credential_tokens();
    let emb: Arc<dyn Embedder> = Arc::new(StubEmbedder);
    let created = super::super::super::handle_task_create(
        json!({ "namespace": NS, "title": "started by update" }),
        emb.clone(),
        f.store.clone(),
    )
    .await;
    let id = serde_json::from_str::<Value>(&created).expect("create reply")["id"]
        .as_str()
        .expect("id")
        .to_string();
    let updated = super::super::super::handle_task_update(
        json!({
            "namespace": NS, "id": id, "status": "in_progress", "session_id": "ses-a",
            "worktree": wt, "cwd": f.root(),
        }),
        emb,
        f.store.clone(),
    )
    .await;
    assert!(!updated.starts_with("ERROR"), "{updated}");
    let file = session_file(f.repo.path());
    let entry = &file["sessions"]["ses-a"];
    assert!(
        entry.get("task_id").is_none() && entry["attestation"].is_string(),
        "{file}"
    );
    let now = chrono::Utc::now().timestamp();
    let reply = send(&f, "local-user", event("compact", "ses-a", &f.root()), now).await;
    assert_eq!(reply["skipped"], Value::Null, "{reply}");
    assert!(notes(&task_of(&f.store, &id).await)
        .iter()
        .any(|n| n.starts_with("handoff (compact")));
    // The update recorded its principal: a repeat claim under it writes
    // the proof again once it is gone.
    let path = active_session_path(f.repo.path());
    let mut file = session_file(f.repo.path());
    file["sessions"].as_object_mut().unwrap().remove("ses-a");
    std::fs::write(&path, file.to_string()).unwrap();
    let reply = super::super::super::handle_task_claim(
        json!({
            "namespace": NS, "id": id, "session_id": "ses-a",
            "worktree": wt, "cwd": f.root(),
        }),
        f.store.clone(),
    )
    .await;
    assert!(!reply.starts_with("ERROR"), "{reply}");
    let file = session_file(f.repo.path());
    assert!(
        file["sessions"]["ses-a"]["attestation"].is_string(),
        "{file}"
    );
}

/// A holder that moves its blocked task back to `in_progress` for another
/// worktree claims it again: the folder it runs in gets the proof, a
/// compaction from there passes, and the principal record names the new
/// claim cycle.
#[cfg(test)]
#[tokio::test]
async fn a_blocked_task_moved_back_for_another_worktree_signs_its_own_folder() {
    let f = fixture().await;
    let wt = side_worktree(&f);
    let id = claim_for_worktree(&f, "ses-a", &wt).await;
    let emb: Arc<dyn Embedder> = Arc::new(StubEmbedder);
    let update = |status: &str| json!({ "namespace": NS, "id": id, "status": status, "session_id": "ses-a", "worktree": wt, "cwd": f.root() });
    let mut block = update("blocked");
    block["note"] = json!("waits on a review");
    let blocked =
        super::super::super::handle_task_update(block, emb.clone(), f.store.clone()).await;
    assert!(!blocked.starts_with("ERROR"), "{blocked}");
    // No proof is left over from the first claim.
    let path = active_session_path(f.repo.path());
    let mut file = session_file(f.repo.path());
    if let Some(sessions) = file["sessions"].as_object_mut() {
        sessions.remove("ses-a");
    }
    std::fs::write(&path, file.to_string()).unwrap();
    let mut resume = update("in_progress");
    resume["note"] = json!("the review is in");
    let back = super::super::super::handle_task_update(resume, emb, f.store.clone()).await;
    assert!(!back.starts_with("ERROR"), "{back}");
    let file = session_file(f.repo.path());
    let entry = &file["sessions"]["ses-a"];
    assert!(
        entry.get("task_id").is_none() && entry["attestation"].is_string(),
        "{file}"
    );
    let task = task_of(&f.store, &id).await;
    let c = claim::read_claim(&task).expect("claim");
    let record = &task[super::super::super::CLAIM_PRINCIPAL_KEY];
    assert_eq!(record["session"], json!("ses-a"), "{record}");
    assert_eq!(record["claimed_at"], json!(c.claimed_at), "{record}");
    let now = chrono::Utc::now().timestamp();
    let reply = send(&f, "local-user", event("compact", "ses-a", &f.root()), now).await;
    assert_eq!(reply["skipped"], Value::Null, "{reply}");
    assert_eq!(reply["ok"], json!(true), "{reply}");
    assert!(notes(&task_of(&f.store, &id).await)
        .iter()
        .any(|n| n.starts_with("handoff (compact")));
}

/// The proof names no task, so the folder the claim came from shows
/// none of the other worktree's work, also after a refresh there; the
/// refresh signs the proof again while the claim is held and drops it
/// once the session holds nothing.
#[cfg(test)]
#[tokio::test]
async fn the_folder_a_claim_came_from_shows_none_of_its_task() {
    let f = fixture().await;
    let wt = side_worktree(&f);
    let id = claim_for_worktree(&f, "ses-a", &wt).await;
    let shows_none = |file: &Value| {
        let entry = &file["sessions"]["ses-a"];
        file.get("task_id").is_none()
            && file.get("session_id").is_none()
            && entry.get("task_id").is_none()
            && entry.get("task_ids").is_none()
    };
    let file = session_file(f.repo.path());
    assert!(shows_none(&file), "{file}");
    assert!(
        file["sessions"]["ses-a"]["attestation"].is_string(),
        "{file}"
    );
    assert_eq!(session_file(Path::new(&wt))["task_id"], json!(id));
    // A refresh of the folder (a snapshot there) keeps it as it is.
    let root = std::path::PathBuf::from(f.root());
    super::super::super::refresh_active_session_file(&f.store, &root, NS, &[], None, None).await;
    let file = session_file(f.repo.path());
    assert!(shows_none(&file), "{file}");
    assert!(
        file["sessions"]["ses-a"]["attestation"].is_string(),
        "{file}"
    );
    // Released, the claim no longer stands behind the proof.
    let released = super::super::super::handle_task_update(
        json!({ "namespace": NS, "id": id, "status": "open", "session_id": "ses-a" }),
        Arc::new(StubEmbedder),
        f.store.clone(),
    )
    .await;
    assert!(!released.starts_with("ERROR"), "{released}");
    super::super::super::refresh_active_session_file(&f.store, &root, NS, &[], None, None).await;
    let file = session_file(f.repo.path());
    assert!(file["sessions"].get("ses-a").is_none(), "{file}");
}

/// A subtask the session claimed in its own folder adds its task to the
/// proof entry there; releasing it keeps the entry (and its signature)
/// while the parent's claim in the other worktree is still held.
#[cfg(test)]
#[tokio::test]
async fn releasing_a_subtask_keeps_the_proof_for_the_claim_elsewhere() {
    let f = fixture().await;
    let wt = side_worktree(&f);
    let parent = claim_for_worktree(&f, "ses-a", &wt).await;
    let emb: Arc<dyn Embedder> = Arc::new(StubEmbedder);
    let created = super::super::super::handle_task_create(
        json!({ "namespace": NS, "title": "a subtask", "parent_id": parent }),
        emb.clone(),
        f.store.clone(),
    )
    .await;
    let sub = serde_json::from_str::<Value>(&created).expect("create reply")["id"]
        .as_str()
        .expect("id")
        .to_string();
    let claimed = super::super::super::handle_task_claim(
        json!({ "namespace": NS, "id": sub, "session_id": "ses-a", "cwd": f.root() }),
        f.store.clone(),
    )
    .await;
    assert!(!claimed.starts_with("ERROR"), "{claimed}");
    assert_eq!(
        session_file(f.repo.path())["sessions"]["ses-a"]["task_id"],
        json!(sub)
    );
    let released = super::super::super::handle_task_update(
        json!({ "namespace": NS, "id": sub, "status": "open", "session_id": "ses-a" }),
        emb,
        f.store.clone(),
    )
    .await;
    assert!(!released.starts_with("ERROR"), "{released}");
    let file = session_file(f.repo.path());
    let entry = &file["sessions"]["ses-a"];
    assert!(entry.get("task_id").is_none(), "{file}");
    assert!(entry["attestation"].is_string(), "{file}");
    let now = chrono::Utc::now().timestamp();
    let reply = send(&f, "local-user", event("compact", "ses-a", &f.root()), now).await;
    assert_eq!(reply["skipped"], Value::Null, "{reply}");
}

/// A claim's entry in its worktree is not a proof: releasing that task
/// while the session holds another claim elsewhere drops the entry, as
/// before; only the folder the session runs in keeps its proof.
#[cfg(test)]
#[tokio::test]
async fn releasing_a_task_drops_its_worktree_entry_while_another_claim_is_held() {
    let f = fixture().await;
    let w1 = side_worktree(&f);
    let w2 = f.repo.path().join("side-worktree-2");
    git(
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "side2",
            &w2.to_string_lossy(),
        ],
        f.repo.path(),
    );
    let w2 = w2.to_string_lossy().into_owned();
    let t1 = claim_for_worktree(&f, "ses-a", &w1).await;
    claim_for_worktree(&f, "ses-a", &w2).await;
    assert!(session_file(Path::new(&w1))["sessions"]["ses-a"]["attestation"].is_string());
    let emb: Arc<dyn Embedder> = Arc::new(StubEmbedder);
    let released = super::super::super::handle_task_update(
        json!({ "namespace": NS, "id": t1, "status": "open", "session_id": "ses-a" }),
        emb,
        f.store.clone(),
    )
    .await;
    assert!(!released.starts_with("ERROR"), "{released}");
    let w1_root = std::path::PathBuf::from(&w1);
    super::super::super::refresh_active_session_file(&f.store, &w1_root, NS, &[], None, None).await;
    let file = session_file(Path::new(&w1));
    assert!(file["sessions"].get("ses-a").is_none(), "{file}");
    let here = session_file(f.repo.path());
    assert!(
        here["sessions"]["ses-a"]["attestation"].is_string(),
        "{here}"
    );
}

/// The session file's top-level holder field, and the replacing session.
const TOP_HOLDER: &str = "session_id";
const NEW_SESSION: &str = "ses-v";

/// The /clear handover signs the new session in the start folder only for
/// the principal the old claim was taken under (or an admin/owner), as a
/// repeat claim does: another principal that reports the old session's end
/// and the new start moves the claim but gets no proof for the new id.
#[tokio::test]
async fn a_handover_by_another_principal_signs_no_proof() {
    ensure_test_credential_tokens();
    let f = fixture().await;
    let wt = side_worktree(&f);
    let id =
        crate::server::with_authenticated_principal("alice", claim_for_worktree(&f, "ses-a", &wt))
            .await;
    // A second claim recorded in the start folder itself: its refresh there
    // must not sign the new session either.
    let local = crate::server::with_authenticated_principal(
        "alice",
        claim_for_worktree(&f, "ses-a", &f.root()),
    )
    .await;
    let now = chrono::Utc::now().timestamp();
    let ended = send(&f, "mallory", event("end", "ses-a", &f.root()), now).await;
    assert_eq!(ended["skipped"], Value::Null, "{ended}");
    // mallory plants an unsigned entry for the new session naming the local
    // claim: the handover must not sign it once the claim moves to ses-v.
    let mut planted = session_file(f.repo.path());
    planted["sessions"][NEW_SESSION] =
        json!({ "task_id": local, "updated_at": chrono::Utc::now().timestamp_millis() });
    std::fs::write(active_session_path(f.repo.path()), planted.to_string()).unwrap();
    let mut start = event("start", "ses-v", &f.root());
    start["replaces"] = json!("ses-a");
    start["replaced_ended"] = json!(true);
    send(&f, "mallory", start, now + 1).await;
    assert_eq!(claim_of(&f.store, &id).await.holder.session_id, "ses-v");
    assert_eq!(claim_of(&f.store, &local).await.holder.session_id, "ses-v");
    let file = session_file(f.repo.path());
    assert!(
        !file["sessions"]["ses-v"]["attestation"].is_string(),
        "another principal got ses-v signed into the start folder: {file}"
    );
    // The handover wrote nothing there: mallory's planted entry and the old
    // session's entry for the local claim are as they were.
    assert_eq!(
        file["sessions"][NEW_SESSION], planted["sessions"][NEW_SESSION],
        "{file}"
    );
    assert_eq!(
        file["sessions"]["ses-a"], planted["sessions"]["ses-a"],
        "{file}"
    );
    assert!(
        // The session file's own top-level holder field, not a task row.
        !(file.get(TOP_HOLDER) == Some(&json!("ses-v")) && file["session_attestation"].is_string()),
        "the start folder's top-level entry was signed for ses-v: {file}"
    );
    // The handover leaves alice as the claim's principal, so mallory's repeat
    // claim for ses-v with the start folder as `cwd` signs nothing there
    // either, and its compaction from there stays refused.
    let repeat = crate::server::with_authenticated_principal(
        "mallory",
        super::super::super::handle_task_claim(
            json!({ "namespace": NS, "id": id, "session_id": NEW_SESSION, "worktree": wt, "cwd": f.root() }),
            f.store.clone(),
        ),
    )
    .await;
    assert!(!repeat.starts_with("ERROR"), "{repeat}");
    let file = session_file(f.repo.path());
    assert!(
        !file["sessions"]["ses-v"]["attestation"].is_string(),
        "mallory's repeat claim signed ses-v after the handover: {file}"
    );
    let compact = send(
        &f,
        "anonymous",
        event("compact", "ses-v", &f.root()),
        now + 2,
    )
    .await;
    // Refused: the folder holds only mallory's unsigned entry for ses-v.
    assert!(compact["skipped"].is_string(), "{compact}");
    assert_eq!(compact["did"], json!([]), "{compact}");
    // alice is still the claim's principal: her repeat claim signs ses-v in
    // the start folder, and its compaction from there passes.
    let repeat = crate::server::with_authenticated_principal(
        "alice",
        super::super::super::handle_task_claim(
            json!({ "namespace": NS, "id": id, "session_id": NEW_SESSION, "worktree": wt, "cwd": f.root() }),
            f.store.clone(),
        ),
    )
    .await;
    assert!(!repeat.starts_with("ERROR"), "{repeat}");
    let file = session_file(f.repo.path());
    assert!(
        file["sessions"]["ses-v"]["attestation"].is_string(),
        "alice's repeat claim did not sign ses-v: {file}"
    );
    let compact = send(
        &f,
        "anonymous",
        event("compact", "ses-v", &f.root()),
        now + 3,
    )
    .await;
    assert_eq!(compact["skipped"], Value::Null, "{compact}");
}

/// The recorded principal of the task's current claim cycle.
async fn principal_of(f: &Fixture, id: &str) -> Option<String> {
    let (task, _) = load_task(&f.store, NS, id).await.unwrap();
    super::super::super::claim_principal(&task.payload).map(str::to_string)
}

/// An admin or owner may hand over any claim: the new session is signed in
/// the start folder, and the claim then runs under the reporter.
#[tokio::test]
async fn a_handover_by_an_admin_or_owner_signs_the_new_session() {
    ensure_test_credential_tokens();
    for reporter in ["admin", "owner"] {
        let f = fixture().await;
        let wt = side_worktree(&f);
        let id = crate::server::with_authenticated_principal(
            "alice",
            claim_for_worktree(&f, "ses-a", &wt),
        )
        .await;
        let now = chrono::Utc::now().timestamp();
        let ended = send(&f, reporter, event("end", "ses-a", &f.root()), now).await;
        assert_eq!(ended["skipped"], Value::Null, "{reporter}: {ended}");
        let mut start = event("start", NEW_SESSION, &f.root());
        start["replaces"] = json!("ses-a");
        start["replaced_ended"] = json!(true);
        send(&f, reporter, start, now + 1).await;
        assert_eq!(claim_of(&f.store, &id).await.holder.session_id, NEW_SESSION);
        let file = session_file(f.repo.path());
        assert!(
            file["sessions"][NEW_SESSION]["attestation"].is_string(),
            "{reporter}: the new session was not signed: {file}"
        );
        assert_eq!(principal_of(&f, &id).await.as_deref(), Some(reporter));
    }
}

/// One handover can move claims the reporter may sign and claims it may not:
/// each claim is judged on its own principal. The reporter's own claim is
/// signed and runs under the reporter; the other keeps its principal.
#[tokio::test]
async fn a_mixed_handover_judges_each_claim_on_its_own_principal() {
    ensure_test_credential_tokens();
    let f = fixture().await;
    let wt = side_worktree(&f);
    let own =
        crate::server::with_authenticated_principal("alice", claim_for_worktree(&f, "ses-a", &wt))
            .await;
    let other =
        crate::server::with_authenticated_principal("bob", claim_for_worktree(&f, "ses-a", &wt))
            .await;
    let now = chrono::Utc::now().timestamp();
    let ended = send(&f, "alice", event("end", "ses-a", &f.root()), now).await;
    assert_eq!(ended["skipped"], Value::Null, "{ended}");
    let mut start = event("start", NEW_SESSION, &f.root());
    start["replaces"] = json!("ses-a");
    start["replaced_ended"] = json!(true);
    send(&f, "alice", start, now + 1).await;
    assert_eq!(
        claim_of(&f.store, &own).await.holder.session_id,
        NEW_SESSION
    );
    assert_eq!(
        claim_of(&f.store, &other).await.holder.session_id,
        NEW_SESSION
    );
    let file = session_file(f.repo.path());
    assert!(
        file["sessions"][NEW_SESSION]["attestation"].is_string(),
        "alice's own claim did not get the new session signed: {file}"
    );
    assert_eq!(principal_of(&f, &own).await.as_deref(), Some("alice"));
    assert_eq!(principal_of(&f, &other).await.as_deref(), Some("bob"));
}

/// A claim with no principal recorded for its cycle (taken by an older
/// daemon) is handed over as
/// before for an anonymous reporter, the default setup, and for an admin:
/// the new session is signed in its start folder and its compaction from
/// there passes. Another named principal gets no signature for it, and the
/// claim keeps no principal.
#[tokio::test]
async fn a_handover_of_a_claim_with_no_recorded_principal_signs_for_anonymous_or_admin() {
    ensure_test_credential_tokens();
    for (reporter, signed) in [("anonymous", true), ("admin", true), ("mallory", false)] {
        let f = fixture().await;
        let wt = side_worktree(&f);
        let id = claim_for_worktree(&f, "ses-a", &wt).await;
        let (mut task, vector) = load_task(&f.store, NS, &id).await.unwrap();
        // A record from another cycle (here naming mallory for the new
        // session) is no record for this one.
        task_obj_mut(&mut task.payload).insert(
            super::super::super::CLAIM_PRINCIPAL_KEY.to_string(),
            json!({ "principal": "mallory", "session": "ses-b", "claimed_at": "2000-01-01T00:00:00Z" }),
        );
        save_task(&f.store, NS, &id, vector, task.payload)
            .await
            .unwrap();
        let now = chrono::Utc::now().timestamp();
        let ended = send(&f, reporter, event("end", "ses-a", &f.root()), now).await;
        assert_eq!(ended["skipped"], Value::Null, "{reporter}: {ended}");
        let mut start = event("start", "ses-b", &f.root());
        start["replaces"] = json!("ses-a");
        start["replaced_ended"] = json!(true);
        send(&f, reporter, start, now + 1).await;
        assert_eq!(claim_of(&f.store, &id).await.holder.session_id, "ses-b");
        let file = session_file(f.repo.path());
        assert_eq!(
            file["sessions"]["ses-b"]["attestation"].is_string(),
            signed,
            "{reporter}: {file}"
        );
        let compact = send(
            &f,
            "anonymous",
            event("compact", "ses-b", &f.root()),
            now + 2,
        )
        .await;
        assert_eq!(
            compact["skipped"].is_null(),
            signed,
            "{reporter}: {compact}"
        );
        if !signed {
            assert_eq!(principal_of(&f, &id).await, None, "{reporter}");
            // The refused handover removes the other cycle's record.
            let (task, _) = load_task(&f.store, NS, &id).await.unwrap();
            assert!(
                task.payload.metadata["task"]
                    .get(super::super::super::CLAIM_PRINCIPAL_KEY)
                    .is_none(),
                "{reporter}: a leftover principal record stayed"
            );
        }
    }
}

/// A principal record for the claim's own cycle that names no principal is
/// malformed, not absent: an anonymous handover is refused, and the record
/// carries over to the new cycle, so a later anonymous handover is refused
/// too.
#[tokio::test]
async fn a_malformed_principal_record_gets_no_anonymous_handover() {
    ensure_test_credential_tokens();
    let f = fixture().await;
    let wt = side_worktree(&f);
    let id = claim_for_worktree(&f, "ses-a", &wt).await;
    let (mut task, vector) = load_task(&f.store, NS, &id).await.unwrap();
    let key = super::super::super::CLAIM_PRINCIPAL_KEY;
    let mut record = task.payload.metadata["task"][key].clone();
    assert!(
        record["session"].is_string(),
        "no record for this cycle: {record}"
    );
    record["principal"] = json!(42);
    task_obj_mut(&mut task.payload).insert(key.to_string(), record);
    save_task(&f.store, NS, &id, vector, task.payload)
        .await
        .unwrap();
    let now = chrono::Utc::now().timestamp();
    let ended = send(&f, "anonymous", event("end", "ses-a", &f.root()), now).await;
    assert_eq!(ended["skipped"], Value::Null, "{ended}");
    let mut start = event("start", "ses-b", &f.root());
    start["replaces"] = json!("ses-a");
    start["replaced_ended"] = json!(true);
    send(&f, "anonymous", start, now + 1).await;
    assert_eq!(claim_of(&f.store, &id).await.holder.session_id, "ses-b");
    let file = session_file(f.repo.path());
    assert!(
        !file["sessions"]["ses-b"]["attestation"].is_string(),
        "the new session was signed: {file}"
    );
    // The record now belongs to the new cycle and still names no principal.
    let (task, _) = load_task(&f.store, NS, &id).await.unwrap();
    let kept = &task.payload.metadata["task"][key];
    assert_eq!(kept["principal"], json!(42), "{kept}");
    assert_eq!(kept["session"], json!("ses-b"), "{kept}");
    assert!(super::super::super::claim_principal_unreadable(
        &task.payload
    ));
}

/// A refused handover writes no session file for a claim recorded in
/// another folder than the start folder either: reporting the start from a
/// side worktree does not get a planted entry signed in the claim's folder.
#[tokio::test]
async fn a_refused_handover_signs_nothing_in_the_claims_own_folder() {
    ensure_test_credential_tokens();
    let f = fixture().await;
    let wt = side_worktree(&f);
    let local = crate::server::with_authenticated_principal(
        "alice",
        claim_for_worktree(&f, "ses-a", &f.root()),
    )
    .await;
    let now = chrono::Utc::now().timestamp();
    let ended = send(&f, "mallory", event("end", "ses-a", &f.root()), now).await;
    assert_eq!(ended["skipped"], Value::Null, "{ended}");
    let mut planted = session_file(f.repo.path());
    planted["sessions"][NEW_SESSION] =
        json!({ "task_id": local, "updated_at": chrono::Utc::now().timestamp_millis() });
    std::fs::write(active_session_path(f.repo.path()), planted.to_string()).unwrap();
    let mut start = event("start", NEW_SESSION, &wt);
    start["replaces"] = json!("ses-a");
    start["replaced_ended"] = json!(true);
    send(&f, "mallory", start, now + 1).await;
    assert_eq!(
        claim_of(&f.store, &local).await.holder.session_id,
        NEW_SESSION
    );
    let file = session_file(f.repo.path());
    assert!(
        !file["sessions"][NEW_SESSION]["attestation"].is_string(),
        "the refused handover signed ses-v in the claim's folder: {file}"
    );
    assert_eq!(
        file, planted,
        "the refused handover rewrote the claim's folder"
    );
    let compact = send(
        &f,
        "anonymous",
        event("compact", NEW_SESSION, &f.root()),
        now + 2,
    )
    .await;
    assert!(compact["skipped"].is_string(), "{compact}");
}
