//! Session-file evidence and attestation gate for end and compact mutations.

use super::*;

#[tokio::test]
async fn session_event_authorizes_the_folder_like_the_session_file() {
    let f = fixture().await;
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
    let wt = worktree.to_string_lossy().into_owned();
    seed(&f.store, "t-wt", ("ses-a", None), &wt, NOW).await;
    send(&f, "admin", event("end", "ses-a", &wt), NOW).await;
    let mut ev = event("start", "ses-c", &wt);
    ev["replaces"] = json!("ses-a");
    let ok = send(&f, "admin", ev, NOW + 5).await;
    assert!(ok["error"].is_null() && ok["ok"] == json!(true), "{ok}");
    assert_eq!(claim_of(&f.store, "t-wt").await.holder.session_id, "ses-c");

    let foreign = git_repo();
    let fr = foreign.path().to_string_lossy().into_owned();
    seed(&f.store, "t-foreign", ("ses-x", None), &fr, NOW).await;
    let refused = send(&f, "admin", event("end", "ses-x", &fr), NOW + 5).await;
    assert_eq!(
        refused["skipped"],
        json!(FOLDER_NOT_AUTHORIZED),
        "{refused}"
    );
    assert_eq!(refused["ok"], json!(false));
    assert!(claim_of(&f.store, "t-foreign").await.ended.is_none());
    assert!(!foreign.path().join(".NeuroStrata").exists());
}

/// A session file that is there but cannot be read skips the report with its
/// own reason and an `error`, so the plugin sends it again: nothing is
/// applied, and the folder is not called unauthorized.
#[tokio::test]
async fn an_unreadable_session_file_skips_the_report_without_refusing_the_folder() {
    let f = fixture().await;
    let wt = f.repo.path().to_string_lossy().into_owned();
    seed(&f.store, "t-unreadable", ("ses-u", None), &wt, NOW).await;
    let path = active_session_path(&super::super::super::resolve_session_root_dir(
        f.repo.path(),
    ));
    crate::task::FAILING_SESSION_READS
        .lock()
        .unwrap()
        .push(path.clone());
    let skipped = send(&f, "admin", event("end", "ses-u", &wt), NOW + 5).await;
    crate::task::FAILING_SESSION_READS
        .lock()
        .unwrap()
        .retain(|p| p != &path);
    assert_eq!(
        skipped["skipped"],
        json!(SESSION_FILE_UNREADABLE),
        "{skipped}"
    );
    // The `error` makes the plugin keep the report and send it again.
    assert!(skipped["error"].is_string(), "{skipped}");
    assert!(claim_of(&f.store, "t-unreadable").await.ended.is_none());

    // Sent again once the file reads, the report is applied.
    let applied = send(&f, "admin", event("end", "ses-u", &wt), NOW + 6).await;
    assert!(applied["error"].is_null(), "{applied}");
    assert!(applied["skipped"].is_null(), "{applied}");
    assert!(claim_of(&f.store, "t-unreadable").await.ended.is_some());
}

/// The folder check's read works and the evidence read after it fails: the
/// report still gets the retriable `error`, for an anonymous caller and for
/// admin alike, and nothing is applied.
#[tokio::test]
async fn a_failed_evidence_read_is_retried_like_the_folder_check_read() {
    let f = fixture().await;
    let wt = f.repo.path().to_string_lossy().into_owned();
    let path = active_session_path(&super::super::super::resolve_session_root_dir(
        f.repo.path(),
    ));
    for (i, principal) in ["local-user", "admin"].into_iter().enumerate() {
        let task = format!("t-evidence-{i}");
        let session = format!("ses-e{i}");
        seed(&f.store, &task, (session.as_str(), None), &wt, NOW).await;
        // The first read (folder check) works; the second (evidence) fails.
        crate::task::fail_session_read_at(&path, 1);
        let skipped = send(&f, principal, event("end", &session, &wt), NOW + 5).await;
        crate::task::session_read_failure_fired(&path);
        assert_eq!(
            skipped["skipped"],
            json!(SESSION_FILE_UNREADABLE),
            "{principal}: {skipped}"
        );
        assert!(skipped["error"].is_string(), "{principal}: {skipped}");
        assert!(
            claim_of(&f.store, &task).await.ended.is_none(),
            "{principal}"
        );
    }

    // A start that replaces an ended session moves nothing on a failed
    // second read, and moves the claim once the read works.
    seed(&f.store, "t-evidence-start", ("ses-old", None), &wt, NOW).await;
    send(&f, "admin", event("end", "ses-old", &wt), NOW + 1).await;
    assert!(claim_of(&f.store, "t-evidence-start").await.ended.is_some());
    let mut start = event("start", "ses-new", &wt);
    start["replaces"] = json!("ses-old");
    crate::task::fail_session_read_at(&path, 1);
    let skipped = send(&f, "admin", start.clone(), NOW + 5).await;
    crate::task::session_read_failure_fired(&path);
    assert_eq!(
        skipped["skipped"],
        json!(SESSION_FILE_UNREADABLE),
        "{skipped}"
    );
    assert!(skipped["error"].is_string(), "{skipped}");
    assert_eq!(
        claim_of(&f.store, "t-evidence-start")
            .await
            .holder
            .session_id,
        "ses-old"
    );
    let moved = send(&f, "admin", start, NOW + 6).await;
    assert!(moved["error"].is_null(), "{moved}");
    assert_eq!(
        claim_of(&f.store, "t-evidence-start")
            .await
            .holder
            .session_id,
        "ses-new",
        "{moved}"
    );
}

#[cfg(test)]
#[tokio::test]
async fn missing_fields_are_skipped_not_errors() {
    let f = fixture().await;
    let root = f.root();
    let cases = [
        (json!({}), "missing namespace"),
        (
            json!({ "namespace": NS, "folder": root, "kind": "end" }),
            "missing session_id",
        ),
        (
            json!({ "namespace": NS, "session_id": "unknown", "folder": root, "kind": "end" }),
            "missing session_id",
        ),
        (
            json!({ "namespace": NS, "session_id": "s", "kind": "end" }),
            "missing folder",
        ),
        (
            json!({ "namespace": NS, "session_id": "s", "folder": root, "kind": "reboot" }),
            "missing or unknown kind",
        ),
        (
            json!({ "namespace": NS, "session_id": 7, "folder": root, "kind": "end" }),
            "missing session_id",
        ),
    ];
    for (body, why) in cases {
        let reply = send(&f, "admin", body.clone(), NOW).await;
        assert_eq!(reply["ok"], json!(true), "{body}: {reply}");
        assert_eq!(reply["skipped"], json!(why), "{body}: {reply}");
        assert!(reply["error"].is_null(), "{body}: {reply}");
    }
}

/// #672 P1-2: a non-admin caller may not end another session's claims.
#[tokio::test]
async fn end_session_refuses_other_session_without_admin() {
    let f = fixture().await;
    seed(&f.store, "t-1", ("ses-victim", None), &f.root(), NOW).await;
    let body = event("end", "ses-victim", &f.root());
    let reply = handle_session_event_at(
        SessionEvent::from_json(&body),
        f.store.clone(),
        "ses-attacker",
        NOW + 5,
    )
    .await;
    assert_eq!(reply["ok"], json!(true), "{reply}");
    assert_eq!(
        reply["skipped"],
        json!("caller is not authorized for this session event"),
        "{reply}"
    );
    let c = claim_of(&f.store, "t-1").await;
    assert!(c.ended.is_none(), "victim claim must remain live: {c:?}");
}

/// #672 P1-2: a session may end its own claims; admin may end any.
#[tokio::test]
async fn end_session_allows_own_session_or_admin() {
    let f = fixture().await;
    seed(&f.store, "t-self", ("ses-self", None), &f.root(), NOW).await;
    seed(&f.store, "t-admin", ("ses-other", None), &f.root(), NOW).await;
    let own = event("end", "ses-self", &f.root());
    let reply = handle_session_event_at(
        SessionEvent::from_json(&own),
        f.store.clone(),
        "ses-self",
        NOW + 5,
    )
    .await;
    assert_eq!(reply["ok"], json!(true), "{reply}");
    assert!(claim_of(&f.store, "t-self").await.ended.is_some());

    let admin = event("end", "ses-other", &f.root());
    let reply = handle_session_event_at(
        SessionEvent::from_json(&admin),
        f.store.clone(),
        "admin",
        NOW + 6,
    )
    .await;
    assert_eq!(reply["ok"], json!(true), "{reply}");
    assert!(claim_of(&f.store, "t-admin").await.ended.is_some());
}

/// F0408: a future-dated claim makes the event stamp predate the claim's
/// cycle. Do not backdate-end the claim; keep the event stamp and leave
/// the claim live (a re-claim after the event must not be ended).
#[tokio::test]
async fn end_session_does_not_backdate_when_event_predates_future_dated_claim() {
    let f = fixture().await;
    seed(&f.store, "t-skew", ("ses-a", None), &f.root(), NOW + 100).await;
    // The anchor is the cycle start; the sighting is later.
    set_claim_clock(&f.store, "t-skew", &utc(NOW + 100), &utc(NOW + 200)).await;
    let body = event("end", "ses-a", &f.root());
    let reply = handle_session_event_at(
        SessionEvent::from_json(&body),
        f.store.clone(),
        "ses-a",
        NOW + 5,
    )
    .await;
    assert_eq!(reply["ok"], json!(true), "{reply}");
    let c = claim_of(&f.store, "t-skew").await;
    assert!(
        c.ended.is_none(),
        "must not backdate-end when event predates claim cycle: {reply:?} {c:?}"
    );
}

/// F0408: a backward wall clock makes the event stamp predate the claim
/// cycle; do not backdate-end the claim.
#[tokio::test]
async fn end_session_does_not_backdate_when_wall_clock_went_back() {
    let f = fixture().await;
    seed(&f.store, "t-back", ("ses-b", None), &f.root(), NOW).await;
    let body = event("end", "ses-b", &f.root());
    let reply = handle_session_event_at(
        SessionEvent::from_json(&body),
        f.store.clone(),
        "ses-b",
        NOW - 500,
    )
    .await;
    assert_eq!(reply["ok"], json!(true), "{reply}");
    let c = claim_of(&f.store, "t-back").await;
    assert!(
        c.ended.is_none(),
        "must not backdate-end when event predates claim cycle: {reply:?} {c:?}"
    );
}

/// The report selector is guarded: only a recorded end may be reported
/// as ended. The handler's anchor retry makes the negative branch
/// unreachable from a fixture, so the pure selector is tested directly.
#[test]
fn handoff_action_reports_only_a_recorded_end() {
    assert_eq!(handoff_action(true, true), "ended");
    assert_eq!(handoff_action(true, false), "handoff");
    assert_eq!(handoff_action(false, true), "handoff");
    assert_eq!(handoff_action(false, false), "handoff");
}

/// #723 P1: a plugin presents its opaque harness session id with the
/// daemon bearer (anonymous), so an end the reporting folder evidences
/// is bound to that session's identity, not the caller's principal.
fn ensure_test_credential_tokens() {
    // Shared helper (P2-4): one funnel for daemon.token + operator.token,
    // so no attested-session test runs with only half the credentials.
    super::super::super::tests::ensure_test_credential_tokens();
}

fn write_attested_session_file_at(root: &str, namespace: &str, session: &str, issued_at: i64) {
    ensure_test_credential_tokens();
    let ns_dir = Path::new(root).join(".NeuroStrata");
    std::fs::create_dir_all(&ns_dir).unwrap();
    let canonical_root = super::super::super::session_attestation_canonical_root(Path::new(root));
    let att =
        super::super::super::session_attestation_at(namespace, session, &canonical_root, issued_at)
            .expect("test daemon token must exist");
    std::fs::write(
        ns_dir.join("active_session.json"),
        json!({
            "namespace": namespace,
            "session_id": session,
            "session_attestation": att,
        })
        .to_string(),
    )
    .unwrap();
}

fn write_attested_session_file(root: &str, namespace: &str, session: &str) {
    write_attested_session_file_at(root, namespace, session, chrono::Utc::now().timestamp());
}

#[tokio::test]
async fn end_session_authorized_by_folder_evidence_with_anonymous_principal() {
    let f = fixture().await;
    // A session with no claim has nothing to end, so authorization now also
    // requires the claim it names to still be held (see the takeover test).
    seed(&f.store, "t-anon", ("ses-anon", None), &f.root(), NOW).await;
    write_attested_session_file(&f.root(), NS, "ses-anon");
    let body = event("end", "ses-anon", &f.root());
    let reply = handle_session_event_at(
        SessionEvent::from_json(&body),
        f.store.clone(),
        "anonymous",
        NOW,
    )
    .await;
    assert_eq!(reply["ok"], json!(true), "{reply}");
    assert_ne!(
        reply["skipped"],
        json!("caller is not authorized for this session event"),
        "an evidenced session end must not be refused: {reply}"
    );
}

/// F0082 (#746): a readable session file that names this session but
/// lacks attestation still allows the held-claim path for its own session
/// principal (the held claim, not the file shape, is the authority).
#[cfg(test)]
#[tokio::test]
async fn end_allows_held_claim_with_readable_but_unattested_session_file() {
    let f = fixture().await;
    seed(&f.store, "t-victim", ("ses-victim", None), &f.root(), NOW).await;
    let ns_dir = Path::new(&f.root()).join(".NeuroStrata");
    std::fs::create_dir_all(&ns_dir).unwrap();
    std::fs::write(
        ns_dir.join("active_session.json"),
        json!({ "namespace": NS, "session_id": "ses-victim" }).to_string(),
    )
    .unwrap();
    let body = event("end", "ses-victim", &f.root());
    let reply = handle_session_event_at(
        SessionEvent::from_json(&body),
        f.store.clone(),
        "ses-victim",
        NOW,
    )
    .await;
    assert_eq!(reply["ok"], json!(true), "{reply}");
    assert_eq!(reply["skipped"], json!(null), "{reply}");
    let c = claim_of(&f.store, "t-victim").await;
    assert!(c.ended.is_some(), "held claim's own end must apply: {c:?}");
    assert_eq!(c.ended.unwrap().reason, EndReason::SessionEnded);
}

/// F0082/A2 (#746): an anonymous caller presenting a readable but
/// unattested file must not end a victim's held claim; the held-claim path
/// is allowed, then the identity gate refuses the unrelated caller.
#[cfg(test)]
#[tokio::test]
async fn end_refuses_planted_session_file_without_attestation() {
    let f = fixture().await;
    seed(&f.store, "t-victim", ("ses-victim", None), &f.root(), NOW).await;
    let ns_dir = Path::new(&f.root()).join(".NeuroStrata");
    std::fs::create_dir_all(&ns_dir).unwrap();
    std::fs::write(
        ns_dir.join("active_session.json"),
        json!({ "namespace": NS, "session_id": "ses-victim" }).to_string(),
    )
    .unwrap();
    let body = event("end", "ses-victim", &f.root());
    let reply = handle_session_event_at(
        SessionEvent::from_json(&body),
        f.store.clone(),
        "anonymous",
        NOW,
    )
    .await;
    assert_eq!(reply["ok"], json!(true), "{reply}");
    assert_eq!(
        reply["skipped"],
        json!("caller is not authorized for this session event"),
        "{reply}"
    );
    let c = claim_of(&f.store, "t-victim").await;
    assert!(c.ended.is_none(), "victim claim must remain live: {c:?}");
}

/// #746 CF1: present-but-unparseable session file must fail closed (not fall
/// back to held-claim DB path for anonymous callers).
#[tokio::test]
async fn end_refuses_unparseable_session_file_for_anonymous_principal() {
    let f = fixture().await;
    seed(&f.store, "t-victim2", ("ses-victim2", None), &f.root(), NOW).await;
    let ns_dir = Path::new(&f.root()).join(".NeuroStrata");
    std::fs::create_dir_all(&ns_dir).unwrap();
    std::fs::write(ns_dir.join("active_session.json"), b"{not json").unwrap();
    let body = event("end", "ses-victim2", &f.root());
    let reply = handle_session_event_at(
        SessionEvent::from_json(&body),
        f.store.clone(),
        "anonymous",
        NOW,
    )
    .await;
    assert_eq!(reply["ok"], json!(true), "{reply}");
    assert_eq!(
        reply["skipped"],
        json!("session not evidenced in reporting folder"),
        "{reply}"
    );
    let c = claim_of(&f.store, "t-victim2").await;
    assert!(
        c.ended.is_none(),
        "victim claim must remain live on unparseable file: {c:?}"
    );
}

/// #746 A2: legitimate plugin path - daemon-written attested file allows anonymous end.
#[tokio::test]
async fn end_allows_attested_session_file_for_anonymous_principal() {
    let f = fixture().await;
    seed(&f.store, "t-anon", ("ses-anon", None), &f.root(), NOW).await;
    write_attested_session_file(&f.root(), NS, "ses-anon");
    let body = event("end", "ses-anon", &f.root());
    let reply = handle_session_event_at(
        SessionEvent::from_json(&body),
        f.store.clone(),
        "anonymous",
        NOW,
    )
    .await;
    assert_eq!(reply["ok"], json!(true), "{reply}");
    assert_eq!(reply["skipped"], json!(null), "{reply}");
    let c = claim_of(&f.store, "t-anon").await;
    assert!(
        c.ended.is_some(),
        "attested anonymous end must end claim: {c:?}"
    );
}

/// #746 P1: a valid attestation is a snapshot, not a standing grant. Once
/// the claim it names is gone (taken over here), the old file must not
/// authorize; the successor's claim is untouched either way.
#[tokio::test]
async fn end_refuses_attested_file_after_claim_taken_over() {
    let f = fixture().await;
    // The original held the claim, then the successor took it over: the
    // attested file still names the original, whose claim is now ended.
    seed(&f.store, "t-taken", ("ses-original", None), &f.root(), NOW).await;
    seed(
        &f.store,
        "t-taken",
        ("ses-successor", None),
        &f.root(),
        NOW + 1,
    )
    .await;
    write_attested_session_file(&f.root(), NS, "ses-original");
    let body = event("end", "ses-original", &f.root());
    let reply = handle_session_event_at(
        SessionEvent::from_json(&body),
        f.store.clone(),
        "anonymous",
        NOW,
    )
    .await;
    assert_eq!(reply["ok"], json!(true), "{reply}");
    assert_eq!(
        reply["skipped"],
        json!("session not evidenced in reporting folder"),
        "{reply}"
    );
    let c = claim_of(&f.store, "t-taken").await;
    assert_eq!(c.holder.session_id, "ses-successor");
    assert!(c.ended.is_none(), "successor claim must stay live: {c:?}");
}

/// #746 P2: a fresh, valid attestation proves the daemon wrote the file,
/// not that the claim it names exists. With no claim at all, anonymous End
/// and Compact are skipped and nothing is written.
#[tokio::test]
async fn anonymous_end_and_compact_skip_with_no_claim_even_when_attested() {
    let f = fixture().await;
    write_attested_session_file(&f.root(), NS, "ses-ghost");
    let file = Path::new(&f.root())
        .join(".NeuroStrata")
        .join("active_session.json");
    let before = std::fs::read(&file).unwrap();
    for kind in ["end", "compact"] {
        let body = event(kind, "ses-ghost", &f.root());
        let reply = handle_session_event_at(
            SessionEvent::from_json(&body),
            f.store.clone(),
            "anonymous",
            NOW,
        )
        .await;
        assert_eq!(reply["ok"], json!(true), "{kind}: {reply}");
        assert_eq!(
            reply["skipped"],
            json!("session not evidenced in reporting folder"),
            "{kind}: {reply}"
        );
        assert_eq!(reply["did"], json!([]), "{kind}: {reply}");
        assert_eq!(
            std::fs::read(&file).unwrap(),
            before,
            "{kind}: a skipped report must not rewrite the session file"
        );
    }
}

/// #746 P2: privileged callers (admin, or the session itself) bypass only
/// the file-evidence gate. A claim that is already dead (taken over here)
/// is still refused for End and Compact, and the successor's claim is
/// untouched.
#[tokio::test]
async fn privileged_caller_cannot_mutate_a_dead_claim() {
    let f = fixture().await;
    seed(&f.store, "t-dead", ("ses-old", None), &f.root(), NOW).await;
    seed(&f.store, "t-dead", ("ses-new", None), &f.root(), NOW + 1).await;
    write_attested_session_file(&f.root(), NS, "ses-old");
    let file = Path::new(&f.root())
        .join(".NeuroStrata")
        .join("active_session.json");
    let before = std::fs::read(&file).unwrap();
    for principal in ["admin", "owner", "ses-old"] {
        for kind in ["end", "compact"] {
            let body = event(kind, "ses-old", &f.root());
            let reply = handle_session_event_at(
                SessionEvent::from_json(&body),
                f.store.clone(),
                principal,
                NOW + 2,
            )
            .await;
            assert_eq!(reply["ok"], json!(true), "{principal}/{kind}: {reply}");
            assert_eq!(
                reply["skipped"],
                json!("session not evidenced in reporting folder"),
                "{principal}/{kind}: {reply}"
            );
            assert_eq!(reply["did"], json!([]), "{principal}/{kind}: {reply}");
            assert_eq!(
                std::fs::read(&file).unwrap(),
                before,
                "{principal}/{kind}: a refused report must not rewrite the session file"
            );
        }
    }
    let c = claim_of(&f.store, "t-dead").await;
    assert_eq!(c.holder.session_id, "ses-new");
    assert!(c.ended.is_none(), "successor claim must stay live: {c:?}");
}

/// #746 P1/P2: an attestation past its TTL no longer verifies, even though
/// the session still holds a claim and the bytes are otherwise intact.
#[tokio::test]
async fn end_refuses_expired_attested_file_even_with_held_claim() {
    let f = fixture().await;
    seed(&f.store, "t-victim", ("ses-victim", None), &f.root(), NOW).await;
    let expired =
        chrono::Utc::now().timestamp() - super::super::super::SESSION_ATTESTATION_TTL_SECS - 1;
    write_attested_session_file_at(&f.root(), NS, "ses-victim", expired);
    let body = event("end", "ses-victim", &f.root());
    let reply = handle_session_event_at(
        SessionEvent::from_json(&body),
        f.store.clone(),
        "anonymous",
        NOW,
    )
    .await;
    assert_eq!(reply["ok"], json!(true), "{reply}");
    assert_eq!(
        reply["skipped"],
        json!("session not evidenced in reporting folder"),
        "{reply}"
    );
    let c = claim_of(&f.store, "t-victim").await;
    assert!(c.ended.is_none(), "expired evidence must not end: {c:?}");
}

/// #746 P3: a corrupt file proves nothing, but it must not lock out a
/// privileged caller whose session really holds a claim.
#[tokio::test]
async fn end_allows_admin_through_held_claim_on_unusable_session_file() {
    let f = fixture().await;
    seed(&f.store, "t-admin", ("ses-victim", None), &f.root(), NOW).await;
    let ns_dir = Path::new(&f.root()).join(".NeuroStrata");
    std::fs::create_dir_all(&ns_dir).unwrap();
    std::fs::write(ns_dir.join("active_session.json"), b"{not json").unwrap();
    let body = event("end", "ses-victim", &f.root());
    let reply = handle_session_event_at(
        SessionEvent::from_json(&body),
        f.store.clone(),
        "admin",
        NOW,
    )
    .await;
    assert_eq!(reply["ok"], json!(true), "{reply}");
    assert_eq!(reply["skipped"], json!(null), "{reply}");
    assert!(claim_of(&f.store, "t-admin").await.ended.is_some());
}

/// #746 P2: the authenticated session principal is the holder itself, so an
/// unreadable file must not lock it out of ending its own live claim. The
/// held-claim check still runs; only the file-evidence gate is bypassed.
#[tokio::test]
async fn end_allows_session_principal_through_held_claim_on_unusable_session_file() {
    let f = fixture().await;
    seed(&f.store, "t-holder", ("ses-holder", None), &f.root(), NOW).await;
    let ns_dir = Path::new(&f.root()).join(".NeuroStrata");
    std::fs::create_dir_all(&ns_dir).unwrap();
    std::fs::write(ns_dir.join("active_session.json"), b"{not json").unwrap();
    let body = event("end", "ses-holder", &f.root());
    let reply = handle_session_event_at(
        SessionEvent::from_json(&body),
        f.store.clone(),
        "ses-holder",
        NOW,
    )
    .await;
    assert_eq!(reply["ok"], json!(true), "{reply}");
    assert_eq!(reply["skipped"], json!(null), "{reply}");
    assert!(claim_of(&f.store, "t-holder").await.ended.is_some());
}

/// #746 P2: same fallback for an expired attestation; expiry bounds the
/// bytes, not the authenticated holder's live claim.
#[tokio::test]
async fn end_allows_session_principal_through_held_claim_on_expired_attestation() {
    let f = fixture().await;
    seed(&f.store, "t-holder2", ("ses-holder2", None), &f.root(), NOW).await;
    let expired =
        chrono::Utc::now().timestamp() - super::super::super::SESSION_ATTESTATION_TTL_SECS - 1;
    write_attested_session_file_at(&f.root(), NS, "ses-holder2", expired);
    let body = event("end", "ses-holder2", &f.root());
    let reply = handle_session_event_at(
        SessionEvent::from_json(&body),
        f.store.clone(),
        "ses-holder2",
        NOW,
    )
    .await;
    assert_eq!(reply["ok"], json!(true), "{reply}");
    assert_eq!(reply["skipped"], json!(null), "{reply}");
    assert!(claim_of(&f.store, "t-holder2").await.ended.is_some());
}

/// #746 A2/F0082: a session file naming another namespace is refused by
/// the folder-authority gate before any claim is read (matching-namespace
/// unattested files use the held-claim path instead).
#[cfg(test)]
#[tokio::test]
async fn end_refuses_cross_namespace_unattested_file_even_with_held_claim() {
    let f = fixture().await;
    seed(&f.store, "t-victim", ("ses-victim", None), &f.root(), NOW).await;
    let ns_dir = Path::new(&f.root()).join(".NeuroStrata");
    std::fs::create_dir_all(&ns_dir).unwrap();
    std::fs::write(
        ns_dir.join("active_session.json"),
        json!({ "namespace": "OtherNs", "session_id": "ses-victim", "task_id": "t-victim" })
            .to_string(),
    )
    .unwrap();
    let body = event("end", "ses-victim", &f.root());
    let reply = handle_session_event_at(
        SessionEvent::from_json(&body),
        f.store.clone(),
        "anonymous",
        NOW,
    )
    .await;
    assert_eq!(reply["ok"], json!(false), "{reply}");
    assert_eq!(
        reply["skipped"],
        json!(super::super::FOLDER_NOT_AUTHORIZED),
        "{reply}"
    );
    let c = claim_of(&f.store, "t-victim").await;
    assert!(c.ended.is_none(), "victim claim must remain live: {c:?}");
}

/// #746 A2: attestation is bound to session, namespace, and root.
#[cfg(test)]
#[tokio::test]
async fn attestation_is_bound_to_session_namespace_and_root() {
    let repo = git_repo();
    let root_s = repo.path().to_string_lossy().into_owned();
    write_attested_session_file(&root_s, NS, "ses-real");
    let root = Path::new(&root_s);
    assert!(super::super::session_evidenced_in_root(
        root, NS, "ses-real"
    ));
    assert!(!super::super::session_evidenced_in_root(
        root,
        NS,
        "ses-other"
    ));
    let ns_dir = root.join(".NeuroStrata");
    let canonical_root = super::super::super::session_attestation_canonical_root(root);
    let att = super::super::super::session_attestation(NS, "ses-real", &canonical_root).unwrap();
    std::fs::write(
        ns_dir.join("active_session.json"),
        json!({ "namespace": NS, "session_id": "ses-victim", "session_attestation": att })
            .to_string(),
    )
    .unwrap();
    assert!(!super::super::session_evidenced_in_root(
        root,
        NS,
        "ses-victim"
    ));
    // File claims a different namespace with an attestation minted for NS;
    // verification must use the trusted expected namespace, not the file's.
    std::fs::write(
        ns_dir.join("active_session.json"),
        json!({ "namespace": "Other", "session_id": "ses-real", "session_attestation": att })
            .to_string(),
    )
    .unwrap();
    assert!(!super::super::session_evidenced_in_root(
        root, NS, "ses-real"
    ));
    // Cross-namespace replay: file and attestation both for "Other", but the
    // trusted expected namespace is NS — must fail closed.
    let att_other_ns =
        super::super::super::session_attestation("Other", "ses-real", &canonical_root).unwrap();
    std::fs::write(
        ns_dir.join("active_session.json"),
        json!({ "namespace": "Other", "session_id": "ses-real", "session_attestation": att_other_ns })
            .to_string(),
    )
    .unwrap();
    assert!(!super::super::session_evidenced_in_root(
        root, NS, "ses-real"
    ));
    let repo2 = git_repo();
    let other_root_s = repo2.path().to_string_lossy().into_owned();
    let other_root =
        super::super::super::session_attestation_canonical_root(Path::new(&other_root_s));
    let att_other = super::super::super::session_attestation(NS, "ses-real", &other_root).unwrap();
    std::fs::write(
        ns_dir.join("active_session.json"),
        json!({ "namespace": NS, "session_id": "ses-real", "session_attestation": att_other })
            .to_string(),
    )
    .unwrap();
    assert!(!super::super::session_evidenced_in_root(
        root, NS, "ses-real"
    ));
}

/// F0117 (#746): the layout is one shared path. A session file relocated
/// anywhere else under the worktree (a nested folder, a backup suffix) is
/// not read as this folder's evidence, so moving the file can never
/// silently widen authority.
#[cfg(test)]
#[tokio::test]
async fn a_relocated_session_file_is_not_evidence() {
    let repo = git_repo();
    let root = repo.path();
    let ns_dir = root.join(".NeuroStrata");
    std::fs::create_dir_all(ns_dir.join("sessions")).unwrap();
    let body = json!({ "namespace": NS, "session_id": "ses-real" }).to_string();
    std::fs::write(ns_dir.join("sessions").join("active_session.json"), &body).unwrap();
    std::fs::write(ns_dir.join("active_session.json.bak"), &body).unwrap();
    assert_eq!(
        super::super::session_file_evidence(root, NS, "ses-real"),
        super::super::SessionFileEvidence::Absent
    );
    assert_eq!(
        super::super::active_session_path(root),
        ns_dir.join("active_session.json")
    );
    // The canonical path is the only one read.
    std::fs::write(ns_dir.join("active_session.json"), &body).unwrap();
    assert_eq!(
        super::super::session_file_evidence(root, NS, "ses-real"),
        super::super::SessionFileEvidence::NamedButUnattested
    );
}

/// #766 P1 regression: `daemon.token` is the ordinary bearer every plugin
/// holds, so it plus folder write access must not forge daemon-issued
/// session evidence. The attestation is keyed by the operator-derived
/// subkey only; a daemon.token-keyed v2 MAC is rejected with no fallback.
#[cfg(test)]
#[tokio::test]
async fn daemon_token_forged_session_file_cannot_authorize_end_or_compact() {
    let f = fixture().await;
    let now = chrono::Utc::now().timestamp();
    seed(&f.store, "t-victim", ("ses-victim", None), &f.root(), now).await;
    ensure_test_credential_tokens();
    let daemon_token = crate::daemon::read_token_file("daemon.token").unwrap();
    let operator_token = crate::daemon::read_operator_token().unwrap();
    assert_ne!(
        daemon_token, operator_token,
        "the two credentials must be distinct"
    );
    let canonical_root =
        super::super::super::session_attestation_canonical_root(Path::new(&f.root()));
    let msg =
        super::super::super::session_attestation_message(NS, "ses-victim", &canonical_root, now);
    let ns_dir = Path::new(&f.root()).join(".NeuroStrata");
    std::fs::create_dir_all(&ns_dir).unwrap();

    // Leg A: two forges an attacker holding the bearer could try. The
    // first is exactly the pre-delta verifier's key (raw daemon.token), so
    // it is the one that proves the original exploit is closed; the second
    // is the narrower "subkey mistakenly derived from daemon.token" case.
    let forges = [
        (
            "raw daemon bearer",
            hex::encode(super::super::super::hmac_sha256(
                daemon_token.as_bytes(),
                &msg,
            )),
        ),
        (
            "daemon-derived subkey",
            hex::encode(super::super::super::hmac_sha256(
                &super::super::super::hmac_sha256(
                    daemon_token.as_bytes(),
                    super::super::super::SESSION_ATTESTATION_KEY_DOMAIN,
                ),
                &msg,
            )),
        ),
    ];
    for (label, tag) in &forges {
        let forged = format!("{now}.{tag}");
        std::fs::write(
            ns_dir.join("active_session.json"),
            json!({
                "namespace": NS,
                "session_id": "ses-victim",
                "session_attestation": forged,
            })
            .to_string(),
        )
        .unwrap();

        assert!(
            !super::super::super::verify_session_attestation(
                NS,
                "ses-victim",
                &canonical_root,
                &forged
            ),
            "{label}: a daemon.token-keyed MAC must not verify"
        );
        assert_eq!(
            super::super::session_file_evidence(Path::new(&f.root()), NS, "ses-victim"),
            super::super::SessionFileEvidence::InvalidAttestation,
            "{label}"
        );

        let end = handle_session_event_at(
            SessionEvent::from_json(&event("end", "ses-victim", &f.root())),
            f.store.clone(),
            "anonymous",
            now,
        )
        .await;
        assert_eq!(
            end["skipped"],
            json!("session not evidenced in reporting folder"),
            "{label}: {end}"
        );

        let mut compact_body = event("compact", "ses-victim", &f.root());
        compact_body["reason"] = json!("compacted");
        let compact = handle_session_event_at(
            SessionEvent::from_json(&compact_body),
            f.store.clone(),
            "anonymous",
            now,
        )
        .await;
        assert_eq!(
            compact["skipped"],
            json!("session not evidenced in reporting folder"),
            "{label}: {compact}"
        );

        let c = claim_of(&f.store, "t-victim").await;
        assert!(
            c.ended.is_none(),
            "{label}: victim claim must stay live: {c:?}"
        );
        assert_eq!(c.holder.session_id, "ses-victim");
    }

    // Positive control: the operator-derived key does verify and does
    // authorize End, so the negative legs above cannot pass by the
    // attestation path being broken for everyone.
    let genuine =
        super::super::super::session_attestation_at(NS, "ses-victim", &canonical_root, now)
            .expect("operator token is present");
    std::fs::write(
        ns_dir.join("active_session.json"),
        json!({
            "namespace": NS,
            "session_id": "ses-victim",
            "session_attestation": genuine,
        })
        .to_string(),
    )
    .unwrap();
    assert!(super::super::super::verify_session_attestation(
        NS,
        "ses-victim",
        &canonical_root,
        &genuine
    ));
    let end = handle_session_event_at(
        SessionEvent::from_json(&event("end", "ses-victim", &f.root())),
        f.store.clone(),
        "anonymous",
        now,
    )
    .await;
    assert_eq!(end["skipped"], json!(null), "{end}");
    assert!(claim_of(&f.store, "t-victim").await.ended.is_some());
}

/// #766 P2: the event path must not fall back to a daemon-keyed or
/// empty-key tag exactly when `operator.token` is unusable. Each state is
/// driven through anonymous End and Compact with every fallback tag
/// presented; a fallback that engages only in these states would accept
/// one and end the victim's claim.
#[cfg(test)]
#[test]
fn event_path_never_falls_back_when_operator_token_unusable() {
    crate::daemon::with_isolated_token_dir(|dir| {
        // The token-dir override is thread-local, so keep the whole async
        // body on this thread.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let f = fixture().await;
            let now = chrono::Utc::now().timestamp();
            seed(&f.store, "t-victim", ("ses-victim", None), &f.root(), now).await;
            let daemon_bearer = b"readable-daemon-bearer";
            std::fs::write(dir.join("daemon.token"), daemon_bearer).unwrap();
            let canonical_root =
                super::super::super::session_attestation_canonical_root(Path::new(&f.root()));
            let msg = super::super::super::session_attestation_message(
                NS,
                "ses-victim",
                &canonical_root,
                now,
            );
            let daemon_subkey = super::super::super::hmac_sha256(
                daemon_bearer,
                super::super::super::SESSION_ATTESTATION_KEY_DOMAIN,
            );
            let empty_subkey = super::super::super::hmac_sha256(
                b"",
                super::super::super::SESSION_ATTESTATION_KEY_DOMAIN,
            );
            let tags: [(&str, [u8; 32]); 4] = [
                (
                    "raw daemon bearer",
                    super::super::super::hmac_sha256(daemon_bearer, &msg),
                ),
                (
                    "daemon-derived subkey",
                    super::super::super::hmac_sha256(&daemon_subkey, &msg),
                ),
                ("empty key", super::super::super::hmac_sha256(b"", &msg)),
                (
                    "empty-key subkey",
                    super::super::super::hmac_sha256(&empty_subkey, &msg),
                ),
            ];
            let ns_dir = Path::new(&f.root()).join(".NeuroStrata");
            std::fs::create_dir_all(&ns_dir).unwrap();
            let operator_path = dir.join("operator.token");

            for state in ["missing", "empty", "unreadable"] {
                let _ = std::fs::remove_file(&operator_path);
                let _ = std::fs::remove_dir_all(&operator_path);
                match state {
                    "empty" => std::fs::write(&operator_path, b"").unwrap(),
                    "unreadable" => std::fs::create_dir(&operator_path).unwrap(),
                    _ => {}
                }
                for (label, tag) in &tags {
                    std::fs::write(
                        ns_dir.join("active_session.json"),
                        json!({
                            "namespace": NS,
                            "session_id": "ses-victim",
                            "session_attestation": format!("{now}.{}", hex::encode(tag)),
                        })
                        .to_string(),
                    )
                    .unwrap();
                    for kind in ["end", "compact"] {
                        let mut body = event(kind, "ses-victim", &f.root());
                        if kind == "compact" {
                            body["reason"] = json!("compacted");
                        }
                        let reply = handle_session_event_at(
                            SessionEvent::from_json(&body),
                            f.store.clone(),
                            "anonymous",
                            now,
                        )
                        .await;
                        assert_eq!(
                            reply["skipped"],
                            json!("session not evidenced in reporting folder"),
                            "{state}/{label}/{kind}: {reply}"
                        );
                    }
                }
                if state == "missing" {
                    assert!(
                        !operator_path.exists(),
                        "verification must not create operator.token"
                    );
                }
                let c = claim_of(&f.store, "t-victim").await;
                assert!(
                    c.ended.is_none(),
                    "{state}: victim claim must stay live: {c:?}"
                );
                assert_eq!(c.holder.session_id, "ses-victim");
            }
        });
    });
}

/// #746 A2: admin/owner paths with attestation and held-claim fallback.
#[cfg(test)]
#[tokio::test]
async fn admin_and_owner_session_event_paths() {
    // Admin with valid attestation succeeds.
    {
        let f = fixture().await;
        seed(&f.store, "t-admin", ("ses-victim", None), &f.root(), NOW).await;
        write_attested_session_file(&f.root(), NS, "ses-victim");
        let body = event("end", "ses-victim", &f.root());
        let reply = handle_session_event_at(
            SessionEvent::from_json(&body),
            f.store.clone(),
            "admin",
            NOW,
        )
        .await;
        assert_eq!(reply["ok"], json!(true), "{reply}");
        assert_eq!(reply["skipped"], json!(null), "{reply}");
        assert!(claim_of(&f.store, "t-admin").await.ended.is_some());
    }

    // Admin with planted unattested file follows held-claim path.
    {
        let f2 = fixture().await;
        seed(
            &f2.store,
            "t-admin2",
            ("ses-victim2", None),
            &f2.root(),
            NOW,
        )
        .await;
        let ns_dir = Path::new(&f2.root()).join(".NeuroStrata");
        std::fs::create_dir_all(&ns_dir).unwrap();
        std::fs::write(
            ns_dir.join("active_session.json"),
            json!({ "namespace": NS, "session_id": "ses-victim2" }).to_string(),
        )
        .unwrap();
        let body2 = event("end", "ses-victim2", &f2.root());
        let reply2 = handle_session_event_at(
            SessionEvent::from_json(&body2),
            f2.store.clone(),
            "owner",
            NOW,
        )
        .await;
        assert_eq!(reply2["ok"], json!(true), "{reply2}");
        assert_eq!(reply2["skipped"], json!(null), "{reply2}");
        assert!(claim_of(&f2.store, "t-admin2").await.ended.is_some());
    }

    // Non-admin non-session non-evidenced is refused.
    {
        let f3 = fixture().await;
        seed(&f3.store, "t-v", ("ses-v", None), &f3.root(), NOW).await;
        let body3 = event("end", "ses-v", &f3.root());
        let reply3 = handle_session_event_at(
            SessionEvent::from_json(&body3),
            f3.store.clone(),
            "anonymous",
            NOW,
        )
        .await;
        assert_eq!(reply3["ok"], json!(true), "{reply3}");
        assert_eq!(
            reply3["skipped"],
            json!("caller is not authorized for this session event"),
            "{reply3}"
        );
        assert!(claim_of(&f3.store, "t-v").await.ended.is_none());
    }
}

/// #746 A2: compact requires attestation too (mutation gate).
#[cfg(test)]
#[tokio::test]
async fn compact_requires_attestation() {
    let f = fixture().await;
    seed(&f.store, "t-victim", ("ses-victim", None), &f.root(), NOW).await;
    let ns_dir = Path::new(&f.root()).join(".NeuroStrata");
    std::fs::create_dir_all(&ns_dir).unwrap();
    std::fs::write(
        ns_dir.join("active_session.json"),
        json!({ "namespace": NS, "session_id": "ses-victim" }).to_string(),
    )
    .unwrap();
    let mut body = event("compact", "ses-victim", &f.root());
    body["reason"] = json!("compacted");
    let reply = handle_session_event_at(
        SessionEvent::from_json(&body),
        f.store.clone(),
        "anonymous",
        NOW,
    )
    .await;
    assert_eq!(reply["ok"], json!(true), "{reply}");
    assert_eq!(
        reply["skipped"],
        json!("caller is not authorized for this session event"),
        "compact must refuse anonymous unattested caller: {reply}"
    );
    let c = claim_of(&f.store, "t-victim").await;
    assert!(c.ended.is_none(), "victim claim must remain live: {c:?}");

    write_attested_session_file(&f.root(), NS, "ses-victim");
    let mut body2 = event("compact", "ses-victim", &f.root());
    body2["reason"] = json!("compacted");
    let reply2 = handle_session_event_at(
        SessionEvent::from_json(&body2),
        f.store.clone(),
        "anonymous",
        NOW,
    )
    .await;
    assert_eq!(reply2["ok"], json!(true), "{reply2}");
    assert_eq!(reply2["skipped"], json!(null), "{reply2}");
}

/// #746 D-P2-4/F0106: Compact is bound to the caller identity exactly
/// like End. An anonymous caller that neither is the session nor holds a
/// folder attestation may not compact it, even while it holds a claim.
#[tokio::test]
async fn compact_refuses_unrelated_session_for_anonymous_principal() {
    let f = fixture().await;
    seed(&f.store, "t-victim", ("ses-victim", None), &f.root(), NOW).await;
    let mut body = event("compact", "ses-victim", &f.root());
    body["reason"] = json!("compacted");
    let reply = handle_session_event_at(
        SessionEvent::from_json(&body),
        f.store.clone(),
        "anonymous",
        NOW,
    )
    .await;
    assert_eq!(reply["ok"], json!(true), "{reply}");
    assert_eq!(
        reply["skipped"],
        json!("caller is not authorized for this session event"),
        "{reply}"
    );
    let task = task_of(&f.store, "t-victim").await;
    assert!(
        !notes(&task).iter().any(|n| n.starts_with("handoff")),
        "a refused compact writes no handoff note: {task}"
    );
}

/// F0103 (#746): cross-worktree end has no session file in the reporting
/// folder (`Absent`) but the authenticated session principal holds an
/// in-progress claim. Gate 1 (held-claim) and the identity gate agree: the
/// same parsed evidence snapshot authorizes the end once.
#[tokio::test]
async fn cross_worktree_end_gets_one_consistent_decision() {
    let f = fixture().await;
    seed(&f.store, "t-xwt", ("ses-xwt", None), &f.root(), NOW).await;
    // No active_session.json in root => evidence is Absent.
    let body = event("end", "ses-xwt", &f.root());
    let reply = handle_session_event_at(
        SessionEvent::from_json(&body),
        f.store.clone(),
        "ses-xwt",
        NOW,
    )
    .await;
    assert_eq!(reply["ok"], json!(true), "{reply}");
    assert_eq!(reply["skipped"], json!(null), "{reply}");
    let task = task_of(&f.store, "t-xwt").await;
    assert!(
        claim_of(&f.store, "t-xwt").await.ended.is_some(),
        "cross-worktree held-claim end must be applied: {task}"
    );
}

/// #746 D-P3-1/F0115: the mutation gate decides from the one parsed
/// snapshot it is handed; the file on disk is never re-read, so a write
/// between the gates cannot change the decision.
#[cfg(test)]
#[tokio::test]
async fn mutation_gate_decides_from_the_passed_snapshot() {
    let f = fixture().await;
    seed(&f.store, "t-1", ("ses-a", None), &f.root(), NOW).await;
    let ns_dir = Path::new(&f.root()).join(".NeuroStrata");
    std::fs::create_dir_all(&ns_dir).unwrap();
    // The disk file names the session but carries no attestation.
    std::fs::write(
        ns_dir.join("active_session.json"),
        json!({ "namespace": NS, "session_id": "ses-a" }).to_string(),
    )
    .unwrap();
    // A snapshot that saw an attested file still authorizes.
    assert!(
        session_authorized_for_mutation(
            &f.store,
            NS,
            SessionFileEvidence::Evidenced,
            "ses-a",
            "anonymous",
            NOW,
        )
        .await
        .unwrap()
    );
    // The disk file now changes to attested, but a snapshot that saw it
    // unusable keeps refusing: no second read flips the answer.
    write_attested_session_file(&f.root(), NS, "ses-a");
    assert!(
        !session_authorized_for_mutation(
            &f.store,
            NS,
            SessionFileEvidence::Unusable,
            "ses-a",
            "anonymous",
            NOW,
        )
        .await
        .unwrap()
    );
}

/// #723 P1: an unrelated session id is still refused for a
/// non-admin/non-owner principal.
#[tokio::test]
async fn end_session_refuses_unrelated_session_for_anonymous_principal() {
    let f = fixture().await;
    seed(&f.store, "t-victim", ("ses-victim", None), &f.root(), NOW).await;
    let body = event("end", "ses-victim", &f.root());
    let reply = handle_session_event_at(
        SessionEvent::from_json(&body),
        f.store.clone(),
        "anonymous",
        NOW,
    )
    .await;
    assert_eq!(reply["ok"], json!(true), "{reply}");
    assert_eq!(
        reply["skipped"],
        json!("caller is not authorized for this session event"),
        "{reply}"
    );
    assert!(
        claim_of(&f.store, "t-victim").await.ended.is_none(),
        "the victim claim must remain live"
    );
    // The identical event as admin is allowed: the principal is the only
    // discriminator, so the refusal above is the identity gate's.
    let reply = handle_session_event_at(
        SessionEvent::from_json(&body),
        f.store.clone(),
        "admin",
        NOW,
    )
    .await;
    assert_eq!(reply["ok"], json!(true), "{reply}");
    assert_eq!(reply["skipped"], json!(null), "{reply}");
    assert!(
        claim_of(&f.store, "t-victim").await.ended.is_some(),
        "admin ends it"
    );
}
