use super::*;

#[test]
fn json_wrapped_shell_payloads_expand_readonly_exemptions() {
    for payload in [
        r#"{"command":"git status --short"}"#,
        r#"{"command":"cargo test --bin neurostrata-mcp"}"#,
        r#"{"command":"gh pr view 300 --json state; git stash list"}"#,
        r#"{"command":"./scripts/gate-receipt.sh --pr 300"}"#,
    ] {
        assert!(
            is_zero_action_exempt_shell_payload("bash", payload),
            "expected exempt: {payload}"
        );
    }
    for payload in [
        r#"{"command":"echo 1"}"#,
        r#"{"command":"rm -rf /tmp/x"}"#,
        r#"{"command":"git checkout -b foo"}"#,
        r#"{"command":"git stash drop"}"#,
        r#"{"command":"gh api repos/x/y -X POST -f body=hi"}"#,
    ] {
        assert!(
            !is_zero_action_exempt_shell_payload("bash", payload),
            "expected not exempt: {payload}"
        );
    }
    // A JSON object with no string command is never exempt.
    assert!(!is_zero_action_exempt_shell_payload(
        "bash",
        r#"{"cmd":42}"#
    ));
}

#[test]
fn shell_exemption_corpus_agrees() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/shell-exemption-verdicts.json"
    );
    let raw = std::fs::read_to_string(path).expect("read corpus");
    let v: serde_json::Value = serde_json::from_str(&raw).expect("parse corpus");
    for case in v["cases"].as_array().expect("cases") {
        let name = case["name"].as_str().unwrap_or("");
        let payload = case["payload"].as_str().expect("payload");
        let expected = case["exempt"].as_bool().expect("exempt");
        let got = is_zero_action_exempt_shell_payload("bash", payload);
        assert_eq!(
            got, expected,
            "corpus case mismatch: {name} payload={payload} got={got} expected={expected}"
        );
    }
}

/// Same inputs and verdicts as the plugin test "stays linear on long
/// blank and env-prefix runs": a quadratic scan takes seconds on
/// these, a linear one milliseconds even in a debug build.
#[test]
fn shell_exemption_stays_linear_on_long_runs() {
    let cases = [
        (format!("ls{}a", " ".repeat(200_000)), true),
        (format!("{}ls", "A=1 ".repeat(50_000)), false),
        (format!("git {}status", "-P ".repeat(50_000)), true),
    ];
    for (cmd, expected) in cases {
        let started = std::time::Instant::now();
        assert_eq!(
            is_zero_action_exempt_shell_payload("bash", &cmd),
            expected,
            "verdict for a {}-char input",
            cmd.len()
        );
        let elapsed = started.elapsed();
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "took {elapsed:?} on a {}-char input",
            cmd.len()
        );
    }
}

/// Plainly read-only shell commands skip the guard's mutating path: no
/// claimed task needed, no Breath gate and no claim renewal. A mutating
/// command with the same arguments still takes every one of those paths.
#[tokio::test(flavor = "multi_thread")]
async fn guard_validate_lets_read_only_shell_skip_the_mutating_path() {
    let (store, _) = store_with_one_rule("probe").await;
    let vector = StubEmbedder.embed("task").await.unwrap();
    let call = |command: &str, mutations: u64| {
        let mut args = serde_json::json!({
            "namespace": "probe",
            "action_type": "bash",
            "payload": serde_json::json!({ "command": command }).to_string(),
            "cwd": "/wt/a",
            "mutations_since_note": mutations
        });
        let session_key = "session_id";
        let worktree_key = "worktree";
        args[session_key] = serde_json::json!("ses_A");
        args[worktree_key] = serde_json::json!("/wt/a");
        args
    };
    let guard = |args: Value| {
        let store = store.clone();
        async move {
            handle_guard_validate(args, store, Arc::new(StubEmbedder), recording_bus().0).await
        }
    };
    let rejected = |reply: &str| guard_bucket(reply) == "DeterministicReject";

    // A task-enabled namespace with no claimed task.
    let mut open = payload("task-open");
    open.memory_type = "task".to_string();
    open.metadata = serde_json::json!({ "task": { "status": "open" } });
    store
        .upsert("probe", "task-open", vector.clone(), open)
        .await
        .unwrap();
    for command in ["ls -la", "cd src && grep -rn x . | head"] {
        let reply = guard(call(command, 0)).await;
        assert!(!rejected(&reply), "{command} needs no claim: {reply}");
    }
    for command in ["rm x", "ls > out.txt", "ls 2>/dev/null"] {
        let reply = guard(call(command, 0)).await;
        assert!(
            reply.contains("Zero-Action Start: no claimed"),
            "{command} still needs a claim: {reply}"
        );
    }

    // A claimed task whose lease is due for renewal, with the Breath
    // counter at its limit.
    let stale_seen =
        (chrono::Utc::now() - chrono::Duration::minutes(10)).format("%Y-%m-%dT%H:%M:%SZ");
    let claim = crate::task::claim::Claim {
        holder: crate::task::claim::Holder::of_caller("ses_A".to_string(), None),
        worktree: Some("/wt/a".to_string()),
        branch: None,
        claimed_at: Some(stale_seen.to_string()),
        last_claimed_at: None,
        earlier_claims: vec![],
        seen_at: Some(stale_seen.to_string()),
        ended: None,
        revived_at: None,
        end_event_ids: vec![],
        history: vec![],
        legacy: false,
        corrupt_downgraded: false,
    };
    let mut task = serde_json::Map::new();
    task.insert("status".into(), serde_json::json!("in_progress"));
    crate::task::claim::write_claim(&mut task, &claim, Some("agent"));
    let mut claimed = payload("task-A");
    claimed.memory_type = "task".to_string();
    claimed.metadata = serde_json::json!({ "task": Value::Object(task) });
    store
        .upsert("probe", "task-A", vector, claimed)
        .await
        .unwrap();
    let seen_at = || {
        let store = store.clone();
        async move {
            let (_, row) = store.get("probe", "task-A").await.unwrap().expect("task");
            crate::task::claim::read_claim(&row.metadata["task"])
                .expect("claim")
                .seen_at
        }
    };

    let reply = guard(call("cat README.md", 5)).await;
    assert!(!rejected(&reply), "no Breath gate for a read: {reply}");
    assert_eq!(
        seen_at().await.as_deref(),
        Some(stale_seen.to_string().as_str()),
        "a read-only command does not renew the claim"
    );

    let reply = guard(call("rm x", 5)).await;
    assert!(
        reply.contains("BreathRequired:"),
        "a mutating command meets the Breath gate: {reply}"
    );
    assert_ne!(
        seen_at().await.as_deref(),
        Some(stale_seen.to_string().as_str()),
        "a mutating command renews the claim"
    );
}
