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
    claim_from(f, session, worktree, &f.root()).await
}

/// [`claim_for_worktree`] from the folder `cwd`.
async fn claim_from(f: &Fixture, session: &str, worktree: &str, cwd: &str) -> String {
    ensure_test_credential_tokens();
    let id = create_task(f, &format!("work of {session}")).await;
    let reply = super::super::super::handle_task_claim(
        json!({
            "namespace": NS, "id": id, "session_id": session,
            "worktree": worktree, "cwd": cwd,
        }),
        f.store.clone(),
    )
    .await;
    assert!(!reply.starts_with("ERROR"), "{reply}");
    id
}

/// Creates a task titled `title`. Returns its id.
async fn create_task(f: &Fixture, title: &str) -> String {
    create_task_with(f, json!({ "title": title })).await
}

/// Creates a task with `fields` (namespace added). Returns its id.
async fn create_task_with(f: &Fixture, mut fields: Value) -> String {
    fields["namespace"] = json!(NS);
    let emb: Arc<dyn Embedder> = Arc::new(StubEmbedder);
    let created = super::super::super::handle_task_create(fields, emb, f.store.clone()).await;
    serde_json::from_str::<Value>(&created).expect("create reply")["id"]
        .as_str()
        .expect("id")
        .to_string()
}

/// A second linked worktree of the fixture's checkout.
fn other_worktree(f: &Fixture) -> std::path::PathBuf {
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
    other
}

/// Whether `folder`'s session file carries any attestation for `session`'s
/// entry, valid or not.
fn attested_in(folder: &Path, session: &str) -> bool {
    std::fs::read_to_string(active_session_path(folder))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .is_some_and(|v| v["sessions"][session]["attestation"].is_string())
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
    super::super::super::refresh_active_session_file(&f.store, &root, NS, None, None).await;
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
        super::super::super::refresh_active_session_file(&f.store, &root, NS, None, None).await;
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
    super::super::super::refresh_active_session_file(&f.store, &root, NS, None, None).await;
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
    super::super::super::refresh_active_session_file(&f.store, &root, NS, None, None).await;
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
        .unwrap_or_else(|e| e.into_inner()) = Some(std::sync::Arc::new(move |site| {
        if site == "after-scan"
            && std::thread::current().id() == me
            && !hook_fired.swap(true, Ordering::SeqCst)
        {
            std::fs::write(&hook_path, &hook_body).unwrap();
        }
    }));
    let _clear = ClearHook;
    let root = std::path::PathBuf::from(f.root());
    super::super::super::refresh_active_session_file(&f.store, &root, NS, None, None).await;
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
    let flaky = FlakyStore::over(f.store.clone());
    flaky.fail_list_global.store(true, Ordering::SeqCst);
    let flaky: Arc<dyn VectorStore> = Arc::new(flaky);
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
        .unwrap_or_else(|e| e.into_inner()) = Some(std::sync::Arc::new(move |site| {
        if site == "after-scan"
            && std::thread::current().id() == me
            && !hook_fired.swap(true, Ordering::SeqCst)
        {
            std::fs::write(&hook_path, &hook_body).unwrap();
        }
    }));
    let _clear = ClearHook;
    let root = std::path::PathBuf::from(f.root());
    super::super::super::refresh_active_session_file(&f.store, &root, NS, None, None).await;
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
        .unwrap_or_else(|e| e.into_inner()) = Some(std::sync::Arc::new(move |site| {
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
    super::super::super::refresh_active_session_file(&f.store, &root, NS, None, None).await;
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
    super::super::super::refresh_active_session_file(&f.store, &root, NS, None, None).await;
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
        .unwrap_or_else(|e| e.into_inner()) = Some(std::sync::Arc::new(move |site| {
        if site == "after-scan"
            && std::thread::current().id() == me
            && !hook_fired.swap(true, Ordering::SeqCst)
        {
            std::fs::write(&hook_path, &hook_body).unwrap();
        }
    }));
    let _clear = ClearHook;
    let root = std::path::PathBuf::from(f.root());
    super::super::super::refresh_active_session_file(&f.store, &root, NS, None, None).await;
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
    let other = other_worktree(&f);
    let id = create_task(&f, "alice's work").await;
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
    assert!(
        !attested_in(&other, "ses-a"),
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
    let other = other_worktree(&f);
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
    assert!(
        !attested_in(&other, "ses-b"),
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
    super::super::super::refresh_active_session_file(&f.store, &root, NS, None, None).await;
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
    super::super::super::refresh_active_session_file(&f.store, &root, NS, None, None).await;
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
    super::super::super::refresh_active_session_file(&f.store, &root, NS, None, None).await;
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
        let id = create_task(&f, &format!("work of {session}")).await;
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
    let sub = create_task_with(&f, json!({ "title": "a subtask", "parent_id": parent })).await;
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
    super::super::super::refresh_active_session_file(&f.store, &root, NS, None, None).await;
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
    let id = create_task_with(&f, json!({ "title": "started by update" })).await;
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
    super::super::super::refresh_active_session_file(&f.store, &root, NS, None, None).await;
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
    super::super::super::refresh_active_session_file(&f.store, &root, NS, None, None).await;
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
    let sub = create_task_with(&f, json!({ "title": "a subtask", "parent_id": parent })).await;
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
    super::super::super::refresh_active_session_file(&f.store, &w1_root, NS, None, None).await;
    let file = session_file(Path::new(&w1));
    assert!(file["sessions"].get("ses-a").is_none(), "{file}");
    let here = session_file(f.repo.path());
    assert!(
        here["sessions"]["ses-a"]["attestation"].is_string(),
        "{here}"
    );
}

/// alice claims a new task for `session` in `wt`, from `wt` itself, so no
/// other folder gets a proof. Returns the task id.
async fn alice_claims_in(f: &Fixture, session: &str, wt: &str) -> String {
    crate::server::with_authenticated_principal("alice", claim_from(f, session, wt, wt)).await
}

/// `principal` repeats `session`'s claim of `id` with `fields` (`worktree`,
/// `cwd`) added.
async fn repeat_claim(f: &Fixture, principal: &str, id: &str, session: &str, fields: Value) {
    let mut args = json!({ "namespace": NS, "id": id, "session_id": session });
    for (k, v) in fields.as_object().expect("fields") {
        args[k] = v.clone();
    }
    let reply = crate::server::with_authenticated_principal(
        principal,
        super::super::super::handle_task_claim(args, f.store.clone()),
    )
    .await;
    assert!(!reply.starts_with("ERROR"), "{reply}");
}

/// Whether `folder`'s session file proves `session` to the end/compact gate.
fn evidenced(folder: &Path, session: &str) -> bool {
    session_evidenced_in_root(folder, NS, session)
}

async fn assert_anonymous_end_refused(f: &Fixture, session: &str, folder: &Path) {
    let now = chrono::Utc::now().timestamp();
    let folder = folder.to_string_lossy().into_owned();
    for kind in ["end", "compact"] {
        let reply = send(f, "anonymous", event(kind, session, &folder), now).await;
        assert_eq!(
            reply["skipped"],
            json!("caller is not authorized for this session event"),
            "{kind} from {folder}: {reply}"
        );
    }
}

async fn mcp_call(f: &Fixture, tool: &str, arguments: Value) -> Value {
    let request: crate::server::JsonRpcRequest = serde_json::from_value(json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": { "name": tool, "arguments": arguments },
    }))
    .expect("request");
    let reply = crate::server::process_mcp_request(
        request,
        Arc::new(StubEmbedder),
        f.store.clone(),
        Arc::new(crate::ingest_jobs::IngestJobs::new()),
        None,
        Arc::new(crate::events::ThalamicBus::new(32)),
    )
    .await;
    assert!(reply.get("error").is_none(), "{tool}: {reply}");
    let text = reply["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default();
    assert!(
        reply["result"]["isError"] != json!(true)
            && !text.starts_with("ERROR")
            && !text.starts_with("BLOCKED"),
        "{tool}: {reply}"
    );
    reply
}

/// A get_snapshot in `folder`, by a caller that names no session.
async fn snapshot_in(f: &Fixture, folder: &Path) {
    let root = folder.to_string_lossy();
    mcp_call(
        f,
        "neurostrata_get_snapshot",
        json!({ "namespace": NS, "project_root": root }),
    )
    .await;
}

/// A memory write naming `folder`: its session-file refresh (#1051).
async fn memory_write_in(f: &Fixture, folder: &Path) {
    let root = folder.to_string_lossy();
    mcp_call(
        f,
        "neurostrata_add_memory",
        json!({
            "namespace": NS, "memory_type": "fact",
            "content": format!("a fact written in {root}"),
            "project_root": root,
        }),
    )
    .await;
}

/// Rewrites `folder`'s session file through `edit`.
fn edit_session_file(folder: &Path, edit: impl FnOnce(&mut Value)) {
    let path = active_session_path(folder);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut file = std::fs::read_to_string(&path)
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .unwrap_or_else(|| json!({ "namespace": NS, "sessions": {} }));
    edit(&mut file);
    std::fs::write(&path, file.to_string()).unwrap();
}

/// neurostrata-ehnw: another principal repeating a live holder's claim
/// with another folder as `worktree` gets nothing signed there.
#[tokio::test]
async fn a_repeat_claim_by_another_principal_signs_nothing_in_the_folder_it_names() {
    let f = fixture().await;
    let wt = side_worktree(&f);
    let other = other_worktree(&f);
    let id = alice_claims_in(&f, "ses-a", &wt).await;
    let folder = other.to_string_lossy();
    let fields = json!({ "worktree": folder, "cwd": folder });
    repeat_claim(&f, "mallory", &id, "ses-a", fields).await;
    assert!(
        !attested_in(&other, "ses-a"),
        "mallory's repeat claim signed ses-a into the folder it named"
    );
    assert_anonymous_end_refused(&f, "ses-a", &other).await;
}

/// neurostrata-ehnw, worktree named, cwd elsewhere: the named folder still
/// gets nothing signed.
#[tokio::test]
async fn a_repeat_claim_by_another_principal_naming_a_worktree_from_elsewhere_signs_nothing_there()
{
    let f = fixture().await;
    let wt = side_worktree(&f);
    let other = other_worktree(&f);
    let id = alice_claims_in(&f, "ses-a", &wt).await;
    let fields = json!({ "worktree": other.to_string_lossy(), "cwd": wt });
    repeat_claim(&f, "mallory", &id, "ses-a", fields).await;
    assert!(
        !attested_in(&other, "ses-a"),
        "mallory's repeat claim signed ses-a into the worktree it named"
    );
    assert_anonymous_end_refused(&f, "ses-a", &other).await;
}

/// neurostrata-ehnw, recorded-folder variant: another principal's
/// cwd-only repeat signs nothing, not even in the claim's own folder. A
/// snapshot there signs the holder again, as for any claim recorded there.
#[tokio::test]
async fn a_repeat_claim_by_another_principal_signs_nothing_but_the_claims_folder_snapshot_does() {
    let f = fixture().await;
    let wt = side_worktree(&f);
    let other = other_worktree(&f);
    let id = alice_claims_in(&f, "ses-a", &wt).await;
    let wt_path = std::path::PathBuf::from(&wt);
    std::fs::remove_file(active_session_path(&wt_path)).unwrap();
    let fields = json!({ "cwd": other.to_string_lossy() });
    repeat_claim(&f, "mallory", &id, "ses-a", fields).await;
    assert!(
        !attested_in(&other, "ses-a"),
        "mallory's cwd-only repeat signed ses-a into its cwd"
    );
    assert!(
        !evidenced(&wt_path, "ses-a"),
        "mallory's repeat claim signed ses-a into the claim's folder"
    );
    snapshot_in(&f, &wt_path).await;
    assert!(
        evidenced(&wt_path, "ses-a"),
        "a snapshot in the claim's folder signs its holder: {}",
        session_file(&wt_path)
    );
}

/// A repeat claim by the principal the claim was taken under still signs
/// the worktree it names.
#[tokio::test]
async fn a_repeat_claim_by_the_same_principal_signs_the_worktree_it_names() {
    let f = fixture().await;
    let wt = side_worktree(&f);
    let other = other_worktree(&f);
    let id = alice_claims_in(&f, "ses-a", &wt).await;
    let folder = other.to_string_lossy();
    let fields = json!({ "worktree": folder, "cwd": folder });
    repeat_claim(&f, "alice", &id, "ses-a", fields).await;
    assert!(evidenced(&other, "ses-a"), "{}", session_file(&other));
}

/// An admin repeating another principal's claim may have its folder signed.
#[tokio::test]
async fn an_admin_repeat_claim_signs_the_worktree_it_names() {
    let f = fixture().await;
    let wt = side_worktree(&f);
    let other = other_worktree(&f);
    let id = alice_claims_in(&f, "ses-a", &wt).await;
    let folder = other.to_string_lossy();
    let fields = json!({ "worktree": folder, "cwd": folder });
    repeat_claim(&f, "admin", &id, "ses-a", fields).await;
    assert!(evidenced(&other, "ses-a"), "{}", session_file(&other));
}

/// B's session file after mallory repeats alice's claim of `ses-a` naming
/// worktree B, on a store whose `global` listing (the Golden Rules read)
/// fails or not. Returns the file's task fields with the task id masked, and
/// whether B proves `ses-a`.
#[cfg(test)]
async fn mallory_repeat_into_other_worktree(fail_rules: bool) -> (Value, bool) {
    let f = fixture().await;
    let wt = side_worktree(&f);
    let other = other_worktree(&f);
    let id = alice_claims_in(&f, "ses-a", &wt).await;
    let flaky: Arc<dyn VectorStore> = Arc::new(FlakyStore {
        fail_lookup: Default::default(),
        inner: f.store.clone(),
        fail_writes: AtomicBool::new(false),
        fail_list: AtomicBool::new(false),
        fail_write_id: std::sync::Mutex::new(None),
        stale_list: std::sync::Mutex::new(None),
        fail_list_global: AtomicBool::new(fail_rules),
    });
    let folder = other.to_string_lossy().into_owned();
    let reply = crate::server::with_authenticated_principal(
        "mallory",
        super::super::super::handle_task_claim(
            json!({
                "namespace": NS, "id": id, "session_id": "ses-a",
                "worktree": folder, "cwd": folder,
            }),
            flaky,
        ),
    )
    .await;
    assert!(!reply.starts_with("ERROR"), "{reply}");
    let file = std::fs::read_to_string(active_session_path(&other))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .unwrap_or(Value::Null);
    let mask = |v: &Value| {
        if v.as_str() == Some(id.as_str()) {
            json!("<task>")
        } else {
            v.clone()
        }
    };
    let fields = json!({
        "task_id": mask(&file["task_id"]),
        "session_id": file["session_id"],
        "session_attestation": file["session_attestation"].is_string(),
        "ses_a_entry": mask(&file["sessions"]["ses-a"]["task_id"]),
    });
    let proved = evidenced(&other, "ses-a");
    if fail_rules {
        assert_anonymous_end_refused(&f, "ses-a", &other).await;
    }
    (fields, proved)
}

/// neurostrata-ehnw: a failed Golden Rules read does not let another
/// principal's repeat claim sign the folder it names. The task fields match
/// the healthy-store outcome and an anonymous End from there is refused.
#[cfg(test)]
#[tokio::test]
async fn a_repeat_claim_by_another_principal_signs_nothing_when_the_rules_read_fails() {
    let (healthy, healthy_proved) = mallory_repeat_into_other_worktree(false).await;
    let (failed, failed_proved) = mallory_repeat_into_other_worktree(true).await;
    assert!(!healthy_proved, "healthy store: {healthy}");
    assert!(
        !failed_proved,
        "a failed rules read signed ses-a into the folder mallory named: {failed}"
    );
    assert_eq!(
        failed, healthy,
        "task fields match the healthy-store outcome"
    );
}

/// Plants an unsigned entry naming `task` for `session` in `folder`'s file,
/// stamped long ago.
fn plant_unsigned_entry(folder: &Path, session: &str, task: &str) {
    edit_session_file(folder, |file| {
        file["sessions"][session] = json!({ "task_id": task, "updated_at": 1 });
    });
    assert!(!attested_in(folder, session));
}

/// The planted entry is gone from `folder`'s file.
fn assert_dropped(folder: &Path, session: &str) {
    let file = session_file(folder);
    assert!(
        file.get("sessions").and_then(|m| m.get(session)).is_none(),
        "the planted entry is dropped: {file}"
    );
}

/// neurostrata-s0gf: a snapshot in a folder never signs an unsigned entry
/// planted there for a session that holds its task elsewhere.
#[tokio::test]
async fn a_snapshot_never_signs_a_planted_entry_naming_a_held_task() {
    let f = fixture().await;
    let wt = side_worktree(&f);
    let id = alice_claims_in(&f, "ses-a", &wt).await;
    assert!(
        evidenced(Path::new(&wt), "ses-a"),
        "the claim signs its own folder"
    );
    plant_unsigned_entry(f.repo.path(), "ses-a", &id);
    snapshot_in(&f, f.repo.path()).await;
    assert!(
        !attested_in(f.repo.path(), "ses-a"),
        "the snapshot signed the planted entry: {}",
        session_file(f.repo.path())
    );
    assert_dropped(f.repo.path(), "ses-a");
    assert_anonymous_end_refused(&f, "ses-a", f.repo.path()).await;
}

/// A planted entry naming a held task is dropped whatever its stamp: none,
/// or one ahead of the clock, does not shelter it as a mid-scan claim.
#[tokio::test]
async fn a_planted_held_task_entry_without_a_past_stamp_is_dropped() {
    let future = chrono::Utc::now().timestamp_millis() + 86_400_000;
    for stamp in [None, Some(json!(future))] {
        let f = fixture().await;
        let wt = side_worktree(&f);
        let id = alice_claims_in(&f, "ses-a", &wt).await;
        edit_session_file(f.repo.path(), |file| {
            let mut entry = json!({ "task_id": id });
            if let Some(stamp) = &stamp {
                entry["updated_at"] = stamp.clone();
            }
            file["sessions"]["ses-a"] = entry;
        });
        snapshot_in(&f, f.repo.path()).await;
        assert!(!attested_in(f.repo.path(), "ses-a"), "stamp {stamp:?}");
        assert_dropped(f.repo.path(), "ses-a");
    }
}

/// Strips the recorded branch and worktree from `id`'s row and claim, as on
/// a row written before attribution.
async fn strip_claim_scope(f: &Fixture, id: &str) {
    let (mut task, vector) = load_task(&f.store, NS, id).await.unwrap();
    let obj = task_obj_mut(&mut task.payload);
    for key in ["branch", "worktree"] {
        obj.remove(key);
        if let Some(claim) = obj.get_mut("claim").and_then(Value::as_object_mut) {
            claim.remove(key);
        }
    }
    save_task(&f.store, NS, id, vector, task.payload)
        .await
        .unwrap();
}

async fn recorded_worktree(f: &Fixture, id: &str) -> Option<String> {
    let (task, _) = load_task(&f.store, NS, id).await.unwrap();
    task.claim_fields()
        .worktree
        .filter(|w| !w.trim().is_empty())
        .map(String::from)
}

/// Another principal's repeat on a claim with no recorded worktree records
/// none: the recorded folder is a signing credential.
#[tokio::test]
async fn a_repeat_claim_by_another_principal_records_no_worktree_for_the_claim() {
    let f = fixture().await;
    let wt = side_worktree(&f);
    let other = other_worktree(&f);
    let id = alice_claims_in(&f, "ses-a", &wt).await;
    strip_claim_scope(&f, &id).await;
    let folder = other.to_string_lossy().into_owned();
    let fields = json!({ "worktree": folder, "cwd": folder });
    repeat_claim(&f, "mallory", &id, "ses-a", fields).await;
    assert_eq!(recorded_worktree(&f, &id).await, None);
    plant_unsigned_entry(&other, "ses-a", &id);
    snapshot_in(&f, &other).await;
    assert!(!attested_in(&other, "ses-a"), "{}", session_file(&other));
    assert_anonymous_end_refused(&f, "ses-a", &other).await;
}

/// On a claim that records no principal (an install without auth), the
/// anonymous caller's repeat still fills the missing worktree.
#[tokio::test]
async fn an_anonymous_repeat_backfills_the_worktree_of_an_unrecorded_claim() {
    let f = fixture().await;
    let wt = side_worktree(&f);
    let other = other_worktree(&f);
    let id = alice_claims_in(&f, "ses-a", &wt).await;
    strip_claim_scope(&f, &id).await;
    let (mut task, vector) = load_task(&f.store, NS, &id).await.unwrap();
    task_obj_mut(&mut task.payload).remove(super::super::super::CLAIM_PRINCIPAL_KEY);
    save_task(&f.store, NS, &id, vector, task.payload)
        .await
        .unwrap();
    let folder = other.to_string_lossy().into_owned();
    let fields = json!({ "worktree": folder, "cwd": folder });
    repeat_claim(&f, "anonymous", &id, "ses-a", fields).await;
    let recorded = recorded_worktree(&f, &id).await.expect("backfilled");
    assert!(
        crate::paths::same_location(&recorded, &folder),
        "{recorded}"
    );
}

/// A principal record of another claim cycle counts as no record, as at the
/// `/clear` handover: an anonymous repeat fills the missing worktree and
/// signs the folder.
#[tokio::test]
async fn an_anonymous_repeat_on_a_record_of_another_cycle_backfills_and_signs() {
    let f = fixture().await;
    let wt = side_worktree(&f);
    let other = other_worktree(&f);
    let id = alice_claims_in(&f, "ses-a", &wt).await;
    strip_claim_scope(&f, &id).await;
    let (mut task, vector) = load_task(&f.store, NS, &id).await.unwrap();
    task_obj_mut(&mut task.payload).insert(
        super::super::super::CLAIM_PRINCIPAL_KEY.into(),
        json!({ "principal": "anonymous", "session": "ses-old", "claimed_at": "2000-01-01T00:00:00Z" }),
    );
    save_task(&f.store, NS, &id, vector, task.payload)
        .await
        .unwrap();
    let folder = other.to_string_lossy().into_owned();
    let fields = json!({ "worktree": folder, "cwd": folder });
    repeat_claim(&f, "anonymous", &id, "ses-a", fields).await;
    let recorded = recorded_worktree(&f, &id).await.expect("backfilled");
    assert!(
        crate::paths::same_location(&recorded, &folder),
        "{recorded}"
    );
    assert!(evidenced(&other, "ses-a"), "{}", session_file(&other));
}

/// neurostrata-s0gf via #1051: a memory write's session-file refresh never
/// signs a planted entry naming a held task.
#[tokio::test]
async fn a_memory_write_never_signs_a_planted_entry_naming_a_held_task() {
    let f = fixture().await;
    let wt = side_worktree(&f);
    let id = alice_claims_in(&f, "ses-a", &wt).await;
    plant_unsigned_entry(f.repo.path(), "ses-a", &id);
    memory_write_in(&f, f.repo.path()).await;
    assert!(
        !attested_in(f.repo.path(), "ses-a"),
        "the memory write signed the planted entry: {}",
        session_file(f.repo.path())
    );
    assert_dropped(f.repo.path(), "ses-a");
    assert_anonymous_end_refused(&f, "ses-a", f.repo.path()).await;
}

/// A change to a global rule refreshes the file of the project the call came
/// from; that refresh signs no planted entry or top level either.
#[cfg(test)]
#[tokio::test]
async fn a_global_rule_change_never_signs_a_planted_entry_in_the_callers_project() {
    let f = fixture().await;
    let wt = side_worktree(&f);
    let id = alice_claims_in(&f, "ses-a", &wt).await;
    let marker = crate::root_marker::RootConfig::new(NS);
    crate::root_marker::write_new_marker(f.repo.path(), &marker).unwrap();
    seed_golden_rules(&f, 1).await;
    plant_unsigned_entry(f.repo.path(), "ses-a", &id);
    edit_session_file(f.repo.path(), |file| {
        file["task_id"] = json!(id);
        file["session_id"] = json!("ses-a");
        file["golden_rules"] = json!([]);
    });
    let args = json!({ "project_root": f.root() });
    super::super::super::refresh_session_file_after_memory_mutation(&f.store, "global", &args)
        .await;
    let file = session_file(f.repo.path());
    assert_eq!(
        file["golden_rules"].as_array().map(Vec::len),
        Some(1),
        "the refresh wrote the file: {file}"
    );
    assert!(
        file.get("task_id").is_none() && file.get("session_attestation").is_none(),
        "{file}"
    );
    assert_dropped(f.repo.path(), "ses-a");
    assert_anonymous_end_refused(&f, "ses-a", f.repo.path()).await;
}

/// neurostrata-s0gf, top level: a planted `task_id`/`session_id` pair naming
/// a held task is not adopted as the folder's task, and its holder is not
/// signed there.
#[cfg(test)]
#[tokio::test]
async fn a_refresh_never_signs_a_planted_top_level_task() {
    let f = fixture().await;
    let wt = side_worktree(&f);
    let id = alice_claims_in(&f, "ses-a", &wt).await;
    edit_session_file(f.repo.path(), |file| {
        file["task_id"] = json!(id);
        file["session_id"] = json!("ses-a");
    });
    memory_write_in(&f, f.repo.path()).await;
    let file = session_file(f.repo.path());
    assert!(
        file.get("session_attestation").is_none() && !attested_in(f.repo.path(), "ses-a"),
        "the refresh signed the planted top-level task: {file}"
    );
    assert!(
        file.get("task_id").is_none() && file.get("session_id").is_none(),
        "the planted top-level task is dropped: {file}"
    );
    assert_anonymous_end_refused(&f, "ses-a", f.repo.path()).await;
}

/// Plants an unsigned top level in `folder` naming alice's held `task` under
/// `ses-a`, stamped far ahead of any real claim.
#[cfg(test)]
fn plant_stamped_top_level(folder: &Path, task: &str) {
    edit_session_file(folder, |file| {
        let top = file.as_object_mut().unwrap();
        top.remove("session_attestation");
        top.insert("task_id".into(), json!(task));
        top.insert("session_id".into(), json!("ses-a"));
        top.insert("task_updated_at".into(), json!(9_000_000_000_000_000_i64));
    });
}

/// Clearing a rejected top level drops its stamp with its task fields, so a
/// later claim with an older stamp still takes the top level.
#[tokio::test]
async fn clearing_a_rejected_top_level_drops_its_stamp() {
    let f = fixture().await;
    let wt = side_worktree(&f);
    let held = alice_claims_in(&f, "ses-a", &wt).await;
    plant_stamped_top_level(f.repo.path(), &held);
    memory_write_in(&f, f.repo.path()).await;
    let file = session_file(f.repo.path());
    assert!(
        file.get("task_id").is_none() && file.get("task_updated_at").is_none(),
        "the cleared top level keeps no stamp: {file}"
    );
    let own = claim_from(&f, "ses-b", &f.root(), &f.root()).await;
    let file = session_file(f.repo.path());
    assert_eq!(file["task_id"], json!(own), "{file}");
}

/// Entries the daemon wrote before attestations existed, for claims
/// recorded in this folder, are signed again by a refresh there: the top
/// level's and another session's in the map.
#[cfg(test)]
#[tokio::test]
async fn a_refresh_signs_unsigned_entries_of_claims_in_its_own_folder() {
    let f = fixture().await;
    let wt = side_worktree(&f);
    let wt_path = std::path::PathBuf::from(&wt);
    claim_from(&f, "ses-a", &wt, &wt).await;
    claim_from(&f, "ses-b", &wt, &wt).await;
    edit_session_file(&wt_path, |file| {
        file.as_object_mut().unwrap().remove("session_attestation");
        for entry in file["sessions"].as_object_mut().unwrap().values_mut() {
            entry.as_object_mut().unwrap().remove("attestation");
        }
    });
    assert!(!evidenced(&wt_path, "ses-a") && !evidenced(&wt_path, "ses-b"));
    memory_write_in(&f, &wt_path).await;
    for session in ["ses-a", "ses-b"] {
        assert!(
            evidenced(&wt_path, session),
            "{session}: {}",
            session_file(&wt_path)
        );
    }
    let file = session_file(&wt_path);
    let top = file["session_id"].as_str().unwrap_or_default();
    let canonical = super::super::super::session_attestation_canonical_root(&wt_path);
    assert!(
        file["session_attestation"].as_str().is_some_and(|att| {
            super::super::super::verify_session_attestation(NS, top, &canonical, att)
        }),
        "the top level is kept and signed: {file}"
    );
}

/// The daemon's own attestation on an entry naming a held task, in a folder
/// that is not the claim's (a claim from a folder outside a git checkout
/// records the daemon's checkout), is renewed by a refresh after it expired.
#[tokio::test]
async fn a_refresh_renews_an_expired_attestation_on_a_held_task_entry() {
    let f = fixture().await;
    let wt = side_worktree(&f);
    let id = alice_claims_in(&f, "ses-a", &wt).await;
    let here = super::super::super::session_attestation_canonical_root(f.repo.path());
    let old = chrono::Utc::now().timestamp() - 30 * 86_400;
    let att = super::super::super::session_attestation_at(NS, "ses-a", &here, old).unwrap();
    edit_session_file(f.repo.path(), |file| {
        file["sessions"]["ses-a"] = json!({ "task_id": id, "attestation": att });
    });
    assert!(!evidenced(f.repo.path(), "ses-a"), "expired");
    snapshot_in(&f, f.repo.path()).await;
    assert!(
        evidenced(f.repo.path(), "ses-a"),
        "{}",
        session_file(f.repo.path())
    );
}

/// An entry naming a held task whose attestation cannot be checked now (a
/// stamp ahead of the clock, or an unreadable verify key) is kept as it
/// is: not dropped, not signed again.
#[cfg(test)]
#[tokio::test]
async fn a_held_task_entry_that_cannot_be_checked_is_kept_as_it_is() {
    for (unreadable_key, top_level) in [(false, false), (true, false), (false, true), (true, true)]
    {
        let case = format!("unreadable_key={unreadable_key} top_level={top_level}");
        let f = fixture().await;
        let wt = side_worktree(&f);
        let id = alice_claims_in(&f, "ses-a", &wt).await;
        let here = super::super::super::session_attestation_canonical_root(f.repo.path());
        let stamp = chrono::Utc::now().timestamp() + if unreadable_key { 0 } else { 600 };
        let att = super::super::super::session_attestation_at(NS, "ses-a", &here, stamp).unwrap();
        edit_session_file(f.repo.path(), |file| {
            file["sessions"]["ses-a"] =
                json!({ "task_id": id, "attestation": att, "updated_at": 1 });
            if top_level {
                file["task_id"] = json!(id);
                file["session_id"] = json!("ses-a");
                file["session_attestation"] = json!(att);
            }
        });
        let root = std::path::PathBuf::from(f.root());
        super::super::super::VERIFY_KEY_UNREADABLE.with(|c| c.set(unreadable_key));
        super::super::super::refresh_active_session_file(&f.store, &root, NS, None, None).await;
        super::super::super::VERIFY_KEY_UNREADABLE.with(|c| c.set(false));
        let file = session_file(f.repo.path());
        assert_eq!(
            file["sessions"]["ses-a"]["attestation"],
            json!(att),
            "{case}: {file}"
        );
        assert!(
            !top_level
                || (file["task_id"] == json!(id) && file["session_attestation"] == json!(att)),
            "{case}: the top level is kept as it is: {file}"
        );
    }
}

/// A top level that names a held task outside its claim's folder, with an
/// attestation that cannot be checked now, is kept as it is, while the rest
/// of the file is refreshed: another session's expired entry of its own is
/// renewed and a stale planted entry is dropped.
#[cfg(test)]
#[tokio::test]
async fn an_uncheckable_top_level_is_kept_while_the_rest_of_the_file_is_refreshed() {
    let f = fixture().await;
    let wt = side_worktree(&f);
    let held = alice_claims_in(&f, "ses-a", &wt).await;
    let other = claim_from(&f, "ses-b", &wt, &wt).await;
    let here = super::super::super::session_attestation_canonical_root(f.repo.path());
    let now = chrono::Utc::now().timestamp();
    let ahead = super::super::super::session_attestation_at(NS, "ses-a", &here, now + 600).unwrap();
    let expired =
        super::super::super::session_attestation_at(NS, "ses-b", &here, now - 30 * 86_400).unwrap();
    // Line breaks and length that session-start normalizing would rewrite.
    let handoff = format!("first line\r\n\n  second line\n{}", "x".repeat(900));
    edit_session_file(f.repo.path(), |file| {
        file["task_id"] = json!(held);
        file["session_id"] = json!("ses-a");
        file["session_attestation"] = json!(ahead);
        file["sessions"]["ses-b"] =
            json!({ "task_id": other, "attestation": expired, "updated_at": 1 });
        file["sessions"]["ses-z"] = json!({ "task_id": other, "updated_at": 1 });
        file["handoff_note"] = json!(handoff);
    });
    memory_write_in(&f, f.repo.path()).await;
    let file = session_file(f.repo.path());
    assert_eq!(
        file["handoff_note"],
        json!(handoff),
        "the kept handoff note is byte for byte"
    );
    assert!(
        file["task_id"] == json!(held)
            && file["session_id"] == json!("ses-a")
            && file["session_attestation"] == json!(ahead),
        "the top level is kept as it is: {file}"
    );
    assert!(
        evidenced(f.repo.path(), "ses-b"),
        "ses-b is renewed: {file}"
    );
    assert_dropped(f.repo.path(), "ses-z");
}

/// Seeds `count` global Golden Rules of about 400 bytes each.
async fn seed_golden_rules(f: &Fixture, count: usize) {
    for i in 0..count {
        let content = format!("RULE: rule {i} {}", "r".repeat(400));
        let vector = StubEmbedder.embed(&content).await.unwrap();
        f.store
            .upsert(
                "global",
                &format!("golden-{i}"),
                vector,
                MemoryPayload {
                    content,
                    user_id: "tester".into(),
                    memory_type: "rule".into(),
                    agent_name: None,
                    location: String::new(),
                    location_lines: String::new(),
                    metadata: json!({}),
                },
            )
            .await
            .unwrap();
    }
}

/// A kept top level's handoff note stays byte for byte while it is no
/// longer than the daemon writes one. A longer one (a hand-edited file) is
/// cut like a new note. The Golden Rules have a budget of their own, so they
/// are the same beside every note.
#[cfg(test)]
#[tokio::test]
async fn a_kept_handoff_note_never_takes_the_golden_rules_room() {
    let cap = super::super::super::SESSION_START_SECTION_MAX_BYTES;
    let mut beside = Vec::new();
    for len in [900usize, 4_096, 20_000] {
        let f = fixture().await;
        seed_golden_rules(&f, 8).await;
        let wt = side_worktree(&f);
        let held = alice_claims_in(&f, "ses-a", &wt).await;
        let here = super::super::super::session_attestation_canonical_root(f.repo.path());
        let now = chrono::Utc::now().timestamp();
        let ahead =
            super::super::super::session_attestation_at(NS, "ses-a", &here, now + 600).unwrap();
        let handoff = format!("first line\n{}", "x".repeat(len - 11));
        assert_eq!(handoff.len(), len);
        edit_session_file(f.repo.path(), |file| {
            file["task_id"] = json!(held);
            file["session_id"] = json!("ses-a");
            file["session_attestation"] = json!(ahead);
            file["handoff_note"] = json!(handoff);
        });
        memory_write_in(&f, f.repo.path()).await;
        let file = session_file(f.repo.path());
        let note = file["handoff_note"].as_str().expect("handoff_note");
        if len <= cap {
            assert_eq!(note, handoff, "{len}: byte for byte");
        } else {
            assert!(
                note.len() <= cap && note.starts_with("first line x"),
                "{len}: cut like a new note: {} bytes",
                note.len()
            );
        }
        let lines = file["golden_rules"].as_array().expect("golden_rules");
        let whole = lines
            .iter()
            .filter(|l| l.as_str().is_some_and(|l| l.starts_with("[rule]")))
            .count();
        assert_eq!(whole, 8, "{len}: every rule keeps its room: {file}");
        beside.push(file["golden_rules"].clone());
    }
    assert!(beside.iter().all(|lines| *lines == beside[0]), "{beside:?}");
}

/// Two claims in the checkout's folder, the newer one then completed or
/// released: its top-level stamp goes with it, so a snapshot makes the
/// older claim the top level.
#[cfg(test)]
#[tokio::test]
async fn a_finished_top_level_task_leaves_no_stamp_over_the_older_claim() {
    for complete in [true, false] {
        let f = fixture().await;
        let older = claim_from(&f, "ses-b", &f.root(), &f.root()).await;
        // Row stamps have whole seconds: date the older claim's row a minute
        // back, so the order below does not rest on two claims' timing.
        let (mut task, vector) = load_task(&f.store, NS, &older).await.unwrap();
        let back = (chrono::Utc::now() - chrono::Duration::seconds(60))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        task_obj_mut(&mut task.payload).insert("updated_at".into(), json!(back));
        save_task(&f.store, NS, &older, vector, task.payload)
            .await
            .unwrap();
        let newer = claim_from(&f, "ses-a", &f.root(), &f.root()).await;
        let stamp =
            |task: Value| super::super::super::session_updated_at(Some(&task["updated_at"]));
        let (older_ts, newer_ts) = (
            stamp(task_of(&f.store, &older).await).expect("older stamp"),
            stamp(task_of(&f.store, &newer).await).expect("newer stamp"),
        );
        assert!(older_ts < newer_ts, "{older_ts} < {newer_ts}");
        let file = session_file(f.repo.path());
        assert_eq!(file["task_id"], json!(newer));
        assert_eq!(file["task_updated_at"], json!(newer_ts), "{file}");
        let emb: Arc<dyn Embedder> = Arc::new(StubEmbedder);
        if complete {
            super::super::super::handle_task_complete(
                json!({
                    "namespace": NS, "id": newer, "session_id": "ses-a",
                    "reason": "done", "memory": { "content": "the newer work is done" },
                }),
                emb,
                f.store.clone(),
                None,
                Arc::new(crate::events::ThalamicBus::new(32)),
            )
            .await
            .expect("complete");
        } else {
            let released = super::super::super::handle_task_update(
                json!({ "namespace": NS, "id": newer, "status": "open", "session_id": "ses-a" }),
                emb,
                f.store.clone(),
            )
            .await;
            assert!(!released.starts_with("ERROR"), "{released}");
        }
        snapshot_in(&f, f.repo.path()).await;
        let file = session_file(f.repo.path());
        assert!(
            file["task_id"] == json!(older) && file["session_id"] == json!("ses-b"),
            "complete={complete}: the older claim is the top level: {file}"
        );
    }
}

/// A failed rule read beside an oversized kept note: the note is cut like a
/// new note, and the file's rule lines stay as they are.
#[cfg(test)]
#[tokio::test]
async fn a_failed_rule_read_beside_an_oversized_kept_note_keeps_whole_rules() {
    let cap = super::super::super::SESSION_START_SECTION_MAX_BYTES;
    for len in [4_096usize, 20_000] {
        let f = fixture().await;
        seed_golden_rules(&f, 8).await;
        let wt = side_worktree(&f);
        let held = alice_claims_in(&f, "ses-a", &wt).await;
        let root = std::path::PathBuf::from(f.root());
        super::super::super::refresh_active_session_file(&f.store, &root, NS, None, None).await;
        let before = session_file(f.repo.path())["golden_rules"].clone();
        assert_eq!(before.as_array().map(Vec::len), Some(8), "{before}");
        let here = super::super::super::session_attestation_canonical_root(f.repo.path());
        let now = chrono::Utc::now().timestamp();
        let ahead =
            super::super::super::session_attestation_at(NS, "ses-a", &here, now + 600).unwrap();
        let handoff = format!("first line\n{}", "x".repeat(len - 11));
        edit_session_file(f.repo.path(), |file| {
            file["task_id"] = json!(held);
            file["session_id"] = json!("ses-a");
            file["session_attestation"] = json!(ahead);
            file["handoff_note"] = json!(handoff);
        });
        let flaky: Arc<dyn VectorStore> = Arc::new(FlakyStore {
            fail_lookup: Default::default(),
            inner: f.store.clone(),
            fail_writes: AtomicBool::new(false),
            fail_list: AtomicBool::new(false),
            fail_write_id: std::sync::Mutex::new(None),
            stale_list: std::sync::Mutex::new(None),
            fail_list_global: AtomicBool::new(true),
        });
        super::super::super::refresh_active_session_file(&flaky, &root, NS, None, None).await;
        let file = session_file(f.repo.path());
        let note = file["handoff_note"].as_str().expect("handoff_note");
        assert_eq!(
            note.len(),
            len.min(cap),
            "{len}: cut only when over the cap"
        );
        assert_eq!(file["golden_rules"], before, "{len}: the rules stay");
    }
}

/// A claim with an older stamp than the folder's top level leaves that top
/// level in place, and its handoff note stays byte for byte: no line break
/// folded, no cut.
#[cfg(test)]
#[tokio::test]
async fn an_older_claim_leaves_the_top_levels_handoff_byte_for_byte() {
    let f = fixture().await;
    let top = claim_from(&f, "ses-a", &f.root(), &f.root()).await;
    let handoff = format!("first line\r\n\n  second line\n{}", "x".repeat(900));
    edit_session_file(f.repo.path(), |file| {
        file["task_updated_at"] = json!(9_000_000_000_000_000_i64);
        file["handoff_note"] = json!(handoff);
    });
    claim_from(&f, "ses-b", &f.root(), &f.root()).await;
    let file = session_file(f.repo.path());
    assert_eq!(file["task_id"], json!(top), "the top level stays: {file}");
    assert_eq!(file["handoff_note"], json!(handoff), "byte for byte");
}

/// Completing or releasing the folder's only task removes its handoff note
/// with its other top-level fields: the file then has no `sessions` map, so
/// a plugin shows its top level as it is, and a note left there would reach
/// the next session.
#[cfg(test)]
#[tokio::test]
async fn a_finished_task_leaves_no_handoff_note_for_the_next_session() {
    for complete in [true, false] {
        let f = fixture().await;
        let id = claim_from(&f, "ses-a", &f.root(), &f.root()).await;
        let emb: Arc<dyn Embedder> = Arc::new(StubEmbedder);
        let noted = super::super::super::handle_task_update(
            json!({ "namespace": NS, "id": id, "note": "HANDOFF: next step", "session_id": "ses-a" }),
            emb.clone(),
            f.store.clone(),
        )
        .await;
        assert!(!noted.starts_with("ERROR"), "{noted}");
        let before = session_file(f.repo.path());
        assert!(before["handoff_note"].is_string(), "{before}");
        if complete {
            super::super::super::handle_task_complete(
                json!({
                    "namespace": NS, "id": id, "session_id": "ses-a",
                    "reason": "done", "memory": { "content": "the work is done" },
                }),
                emb,
                f.store.clone(),
                None,
                Arc::new(crate::events::ThalamicBus::new(32)),
            )
            .await
            .expect("complete");
        } else {
            let released = super::super::super::handle_task_update(
                json!({ "namespace": NS, "id": id, "status": "open", "session_id": "ses-a" }),
                emb,
                f.store.clone(),
            )
            .await;
            assert!(!released.starts_with("ERROR"), "{released}");
        }
        let file = session_file(f.repo.path());
        assert!(
            file.get("task_id").is_none() && file.get("handoff_note").is_none(),
            "complete={complete}: no handoff note is left: {file}"
        );
    }
}

/// Releasing the session's primary task promotes its sibling with the
/// sibling's own stamp, so the finished task's newer stamp does not keep a
/// later claim from becoming the session's primary.
#[cfg(test)]
#[tokio::test]
async fn a_promoted_sibling_carries_its_own_stamp() {
    let f = fixture().await;
    let parent = claim_from(&f, "ses-a", &f.root(), &f.root()).await;
    let sub = create_task_with(&f, json!({ "title": "a subtask", "parent_id": parent })).await;
    let claimed = super::super::super::handle_task_claim(
        json!({
            "namespace": NS, "id": sub, "session_id": "ses-a",
            "worktree": f.root(), "cwd": f.root(),
        }),
        f.store.clone(),
    )
    .await;
    assert!(!claimed.starts_with("ERROR"), "{claimed}");
    // Date the parent's row a minute back: its stamp is then distinct from
    // the subtask's, whatever the claims' timing.
    let (mut task, vector) = load_task(&f.store, NS, &parent).await.unwrap();
    let back = (chrono::Utc::now() - chrono::Duration::seconds(60))
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    task_obj_mut(&mut task.payload).insert("updated_at".into(), json!(back));
    save_task(&f.store, NS, &parent, vector, task.payload)
        .await
        .unwrap();
    let parent_ts = super::super::super::session_updated_at(Some(&json!(back))).unwrap();
    let entry = &session_file(f.repo.path())["sessions"]["ses-a"];
    assert_eq!(entry["task_id"], json!(sub), "{entry}");
    assert_ne!(entry["task_updated_at"], json!(parent_ts), "{entry}");
    let emb: Arc<dyn Embedder> = Arc::new(StubEmbedder);
    let released = super::super::super::handle_task_update(
        json!({ "namespace": NS, "id": sub, "status": "open", "session_id": "ses-a" }),
        emb,
        f.store.clone(),
    )
    .await;
    assert!(!released.starts_with("ERROR"), "{released}");
    let file = session_file(f.repo.path());
    let entry = &file["sessions"]["ses-a"];
    assert_eq!(entry["task_id"], json!(parent), "{file}");
    assert_eq!(
        entry["task_updated_at"],
        json!(parent_ts),
        "the sibling ranks by its own stamp: {file}"
    );
}

/// A session entry a task left: a new primary ranks by the stamp read for
/// it, or none; an unchanged primary keeps its own stamp.
#[test]
fn a_session_entry_ranks_its_primary_by_its_own_stamp() {
    let entry = || {
        json!({ "task_id": "a", "task_ids": ["a", "b"], "task_updated_at": 300 })
            .as_object()
            .unwrap()
            .clone()
    };
    let mut same = entry();
    super::super::super::set_entry_tasks(&mut same, vec!["a".into()], None);
    assert_eq!(same["task_updated_at"], json!(300), "unchanged primary");
    let mut unread = entry();
    super::super::super::set_entry_tasks(&mut unread, vec!["b".into()], None);
    assert!(unread.get("task_updated_at").is_none(), "{unread:?}");
    let mut read = entry();
    super::super::super::set_entry_tasks(&mut read, vec!["b".into()], Some(100));
    assert_eq!(read["task_updated_at"], json!(100));
    assert_eq!(read["task_id"], json!("b"));
}

/// A snapshot that drops a session's finished primary from its entry
/// leaves the survivor without the finished task's stamp.
#[cfg(test)]
#[tokio::test]
async fn a_snapshot_dropping_a_finished_primary_drops_its_stamp() {
    let f = fixture().await;
    let held = claim_from(&f, "ses-a", &f.root(), &f.root()).await;
    let gone = create_task(&f, "finished elsewhere").await;
    edit_session_file(f.repo.path(), |file| {
        let entry = &mut file["sessions"]["ses-a"];
        entry["task_id"] = json!(gone);
        entry["task_ids"] = json!([gone, held]);
        entry["task_updated_at"] = json!(9_000_000_000_000_000_i64);
    });
    snapshot_in(&f, f.repo.path()).await;
    let file = session_file(f.repo.path());
    let entry = &file["sessions"]["ses-a"];
    assert_eq!(entry["task_id"], json!(held), "{file}");
    assert_ne!(
        entry["task_updated_at"],
        json!(9_000_000_000_000_000_i64),
        "the survivor does not keep the finished task's stamp: {file}"
    );
}

/// A stamp left in a file with no top-level task (an older daemon's
/// cleanup), or with blank task and session ids, does not keep the folder's
/// live claim off the top level.
#[cfg(test)]
#[tokio::test]
async fn a_leftover_stamp_with_no_top_level_task_ranks_nothing() {
    for blank in [None, Some(""), Some("  ")] {
        let f = fixture().await;
        let own = claim_from(&f, "ses-b", &f.root(), &f.root()).await;
        edit_session_file(f.repo.path(), |file| {
            let top = file.as_object_mut().unwrap();
            for key in ["task_id", "status", "session_id", "session_attestation"] {
                top.remove(key);
            }
            if let Some(blank) = blank {
                top.insert("task_id".into(), json!(blank));
                top.insert("session_id".into(), json!(blank));
            }
            top.insert("task_updated_at".into(), json!(9_000_000_000_000_000_i64));
            top.insert("handoff_note".into(), json!("a finished task's note"));
        });
        snapshot_in(&f, f.repo.path()).await;
        let file = session_file(f.repo.path());
        assert_eq!(file["task_id"], json!(own), "{blank:?}: {file}");
        assert_ne!(
            file["handoff_note"],
            json!("a finished task's note"),
            "{blank:?}: {file}"
        );
    }
}

/// Releasing a session's task does not promote a sibling another session
/// has taken over since: the entry shows only this session's own claims.
#[cfg(test)]
#[tokio::test]
async fn a_sibling_another_session_took_over_is_not_promoted() {
    let f = fixture().await;
    let parent = claim_from(&f, "ses-a", &f.root(), &f.root()).await;
    let sub = create_task_with(&f, json!({ "title": "a subtask", "parent_id": parent })).await;
    let claimed = super::super::super::handle_task_claim(
        json!({
            "namespace": NS, "id": sub, "session_id": "ses-a",
            "worktree": f.root(), "cwd": f.root(),
        }),
        f.store.clone(),
    )
    .await;
    assert!(!claimed.starts_with("ERROR"), "{claimed}");
    // ses-b takes the parent over; ses-a's entry in this folder still
    // lists it.
    let (mut task, vector) = load_task(&f.store, NS, &parent).await.unwrap();
    let mut c = claim::read_claim(&task.payload.metadata["task"]).unwrap();
    c.holder.session_id = "ses-b".into();
    claim::write_claim(task_obj_mut(&mut task.payload), &c, None);
    save_task(&f.store, NS, &parent, vector, task.payload)
        .await
        .unwrap();
    let emb: Arc<dyn Embedder> = Arc::new(StubEmbedder);
    let released = super::super::super::handle_task_update(
        json!({ "namespace": NS, "id": sub, "status": "open", "session_id": "ses-a" }),
        emb,
        f.store.clone(),
    )
    .await;
    assert!(!released.starts_with("ERROR"), "{released}");
    let file = session_file(f.repo.path());
    assert_ne!(
        file["sessions"]["ses-a"]["task_id"],
        json!(parent),
        "another session's claim is not promoted into ses-a's entry: {file}"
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
        let started = send(&f, reporter, start, now + 1).await;
        let entry = started["did"]
            .as_array()
            .and_then(|d| d.iter().find(|e| e["task_id"] == json!(id)))
            .unwrap_or_else(|| panic!("{reporter}: no entry for {id}: {started}"));
        assert!(entry.get("signed").is_none(), "{reporter}: {started}");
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
    let started = send(&f, "alice", start, now + 1).await;
    // The reply marks only the claim alice may not sign for.
    let entry = |id: &str| {
        started["did"]
            .as_array()
            .and_then(|d| d.iter().find(|e| e["task_id"] == id))
            .cloned()
            .unwrap_or_else(|| panic!("no handover entry for {id}: {started}"))
    };
    let own_entry = entry(&own);
    assert_eq!(own_entry["action"], "handed_over", "{started}");
    assert!(own_entry.get("signed").is_none(), "{started}");
    let other_entry = entry(&other);
    assert_eq!(other_entry["action"], "handed_over", "{started}");
    assert_eq!(other_entry["signed"], json!(false), "{started}");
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
        let started = send(&f, reporter, start, now + 1).await;
        let entry = started["did"]
            .as_array()
            .and_then(|d| d.iter().find(|e| e["task_id"] == json!(id)))
            .unwrap_or_else(|| panic!("{reporter}: no entry for {id}: {started}"));
        assert_eq!(entry["action"], "handed_over", "{reporter}: {started}");
        if signed {
            assert!(entry.get("signed").is_none(), "{reporter}: {started}");
        } else {
            assert_eq!(entry["signed"], json!(false), "{reporter}: {started}");
        }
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

/// A session that ends, is resumed and ends again: the holder's call that
/// revives the ended claim signs the session in the claim's folder again, so
/// the second end passes the gate, writes its note and ends the claim. Main
/// refused it ("caller is not authorized for this session event"): the first
/// end's note refresh dropped the session's entry and the revive wrote none.
#[tokio::test]
async fn a_resumed_session_ends_again() {
    let f = fixture().await;
    let root = f.root();
    let id = crate::server::with_authenticated_principal(
        "anonymous",
        claim_from(&f, "ses-a", &root, &root),
    )
    .await;
    let now = chrono::Utc::now().timestamp();
    let mut end = event("end", "ses-a", &root);
    end["excerpt"] = json!("the first turn's last message");
    let first = send(&f, "anonymous", end, now).await;
    assert_eq!(first["skipped"], Value::Null, "{first}");
    assert!(claim_of(&f.store, &id).await.ended.is_some(), "{first}");
    let revived = crate::server::with_authenticated_principal(
        "anonymous",
        crate::task::resolve::renew_seen_at(
            &f.store,
            NS,
            &id,
            "ses-a",
            now + 30,
            Some(root.as_str()),
            crate::task::claim::ReviveCall::Write,
        ),
    )
    .await;
    assert!(revived, "the holder's call revives");
    assert!(
        attested_in(f.repo.path(), "ses-a"),
        "{}",
        session_file(f.repo.path())
    );
    let mut end = event("end", "ses-a", &root);
    end["excerpt"] = json!("the resumed turn's last message");
    let second = send(&f, "anonymous", end, now + 40).await;
    assert_eq!(second["skipped"], Value::Null, "{second}");
    assert!(claim_of(&f.store, &id).await.ended.is_some(), "{second}");
    // The task keeps one handoff note, and the second end's replaces the first.
    let notes = notes(&task_of(&f.store, &id).await);
    let handoffs: Vec<_> = notes
        .iter()
        .filter(|n| n.starts_with("handoff (end"))
        .collect();
    assert!(
        handoffs.len() == 1 && handoffs[0].contains("the resumed turn's last message"),
        "the second end writes its note: {notes:?}"
    );
}

/// A session id is no credential: a call under an unprivileged principal
/// other than the claim's may revive the claim it names, but signs no folder
/// for it, so that principal cannot end the session from there.
#[tokio::test]
async fn a_revive_under_another_principal_signs_nothing() {
    for principal in ["intruder", "anonymous"] {
        let f = fixture().await;
        let root = f.root();
        let id = crate::server::with_authenticated_principal(
            "local-user",
            claim_from(&f, "ses-a", &root, &root),
        )
        .await;
        let now = chrono::Utc::now().timestamp();
        let first = send(&f, "local-user", event("end", "ses-a", &root), now).await;
        assert_eq!(first["skipped"], Value::Null, "{first}");
        assert!(
            !attested_in(f.repo.path(), "ses-a"),
            "the end drops the entry"
        );
        let revived = crate::server::with_authenticated_principal(
            principal,
            crate::task::resolve::renew_seen_at(
                &f.store,
                NS,
                &id,
                "ses-a",
                now + 30,
                Some(root.as_str()),
                crate::task::claim::ReviveCall::Write,
            ),
        )
        .await;
        assert!(revived, "{principal}: the call revives");
        assert!(
            claim_of(&f.store, &id).await.ended.is_none(),
            "{principal}: revived"
        );
        assert!(
            !attested_in(f.repo.path(), "ses-a"),
            "{principal}: {}",
            session_file(f.repo.path())
        );
        let end = send(&f, principal, event("end", "ses-a", &root), now + 40).await;
        assert_eq!(
            end["skipped"],
            json!("caller is not authorized for this session event"),
            "{principal}: {end}"
        );
    }
}

/// A session that claimed its task for another worktree and is resumed in
/// the folder it runs in: the file lookup that revives the claim names no
/// folder, so only the proxy's `cwd` says where the session runs. The revive
/// signs the session there, and its end from there passes.
#[tokio::test]
async fn a_revive_signs_the_folder_the_session_runs_in() {
    let f = fixture().await;
    let wt = side_worktree(&f);
    let root = f.root();
    let id = crate::server::with_authenticated_principal(
        "anonymous",
        claim_for_worktree(&f, "ses-a", &wt),
    )
    .await;
    let now = chrono::Utc::now().timestamp();
    let first = send(&f, "anonymous", event("end", "ses-a", &root), now).await;
    assert_eq!(first["skipped"], Value::Null, "{first}");
    // The folder's proof from the claim is gone (aged out, or the file was
    // replaced): only the revive can sign the session here again.
    std::fs::remove_file(active_session_path(f.repo.path())).unwrap();
    let fields = crate::task::tool_receipts::build_dispatch_receipt(
        "evt-resume".to_string(),
        now + 30,
        "ses-a".to_string(),
        NS.to_string(),
        "neurostrata_memories_for_file".to_string(),
        "src/lib.rs",
        &json!({ "memories": [] }).to_string(),
        false,
        1,
    );
    crate::server::with_authenticated_principal(
        "anonymous",
        crate::task::record_tool_receipt_renewing_from(
            &f.store,
            fields,
            Some(root.as_str()),
            None,
            Some(root.as_str()),
        ),
    )
    .await;
    assert!(claim_of(&f.store, &id).await.ended.is_none(), "revived");
    assert!(
        attested_in(f.repo.path(), "ses-a"),
        "{}",
        session_file(f.repo.path())
    );
    let second = send(&f, "anonymous", event("end", "ses-a", &root), now + 40).await;
    assert_eq!(second["skipped"], Value::Null, "{second}");
    assert!(claim_of(&f.store, &id).await.ended.is_some(), "{second}");
}

/// A revive does not create a worktree folder that was removed after the
/// claim: the recorded folder's refresh is skipped, and the folder the session
/// runs in is still signed.
#[tokio::test]
async fn a_revive_does_not_recreate_a_removed_worktree() {
    let f = fixture().await;
    let wt = side_worktree(&f);
    let root = f.root();
    let id = crate::server::with_authenticated_principal(
        "anonymous",
        claim_for_worktree(&f, "ses-a", &wt),
    )
    .await;
    let now = chrono::Utc::now().timestamp();
    let first = send(&f, "anonymous", event("end", "ses-a", &root), now).await;
    assert_eq!(first["skipped"], Value::Null, "{first}");
    git(&["worktree", "remove", "--force", &wt], f.repo.path());
    assert!(!Path::new(&wt).exists());
    let revived = crate::server::with_authenticated_principal(
        "anonymous",
        crate::task::resolve::renew_seen_at_signing(
            &f.store,
            NS,
            &id,
            "ses-a",
            now + 30,
            [None, Some(root.as_str())],
            crate::task::claim::ReviveCall::Write,
        ),
    )
    .await;
    assert!(revived, "the holder's call revives");
    assert!(!Path::new(&wt).exists(), "the removed worktree stays gone");
    assert!(
        attested_in(f.repo.path(), "ses-a"),
        "{}",
        session_file(f.repo.path())
    );
}
