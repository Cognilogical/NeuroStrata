//! Which rules each principal may read.

use super::*;

fn report_as(principal: &str, ledger: &DeliveredLedger, start: EpochStart) {
    crate::server::as_principal(principal, || {
        ledger.begin_session_epoch(&scope(), start);
    });
}

#[test]
fn golden_rules_principal_reset_matrix() {
    // The base principal comes from the environment. The lock is taken
    // before the runtime runs, so no guard is held across an await.
    let _env = crate::rebac::ENV_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let base = crate::rebac::current_authenticated_principal();
            let (alice, bob) = ("alice-gr", "bob-gr");
            let (_tmp, store) = temp_store().await;
            pinned(&store, "gr-1", "one").await;
            let ledger = DeliveredLedger::default();
            let one = strings(&["gr-1"]);
            let got = |p: String, r: &str| {
                let (store, ledger, r) = (store.clone(), ledger.clone(), r.to_string());
                async move { shown(&call_as(&p, &store, &ledger, tracked(&r)).await) }
            };

            report_as(&base, &ledger, EpochStart::Startup);
            assert_eq!(got(base.clone(), "b1").await, one);
            assert!(got(base.clone(), "b2").await.is_empty(), "base holds it");
            // Only the reporting scope is tracked: alice is untracked.
            let untracked = call_as(alice, &store, &ledger, tracked("a0")).await;
            assert_ok(&untracked, false);
            assert_eq!(shown(&untracked), one);

            // A named report resets the base principal's scope.
            report_as(alice, &ledger, EpochStart::Startup);
            assert_eq!(got(alice.into(), "a1").await, one);
            assert_eq!(got(base.clone(), "b3").await, one, "named-to-base reset");
            // Two named principals never reset each other.
            report_as(bob, &ledger, EpochStart::Startup);
            assert!(got(alice.into(), "a2").await.is_empty(), "named-to-named");
            assert_eq!(got(bob.into(), "c1").await, one);
            // A base report resets every named principal's existing scope.
            report_as(&base, &ledger, EpochStart::Compact);
            assert_eq!(got(alice.into(), "a3").await, one, "base-to-named reset");
            assert_eq!(got(bob.into(), "c2").await, one, "base-to-named reset");
        });
}

/// The trigger reads the rules the authenticated principal may read, as claim
/// does: a restricted rule reaches the principals allowed to read it, and
/// no other principal sees it in any field.
#[tokio::test]
async fn golden_rules_restricted_rule_reaches_allowed_principals() {
    let (_tmp, store) = store_with_restricted().await;
    let all = strings(&["gr-1", "gr-secret", "g-secret"]);
    for principal in ["alice-gr", "admin", "owner"] {
        let ledger = DeliveredLedger::default();
        report_as(principal, &ledger, EpochStart::Startup);
        let reply = call_as(principal, &store, &ledger, json!({})).await;
        assert_ok(&reply, false);
        assert_eq!(shown(&reply), all, "{principal}: {reply}");
        let tracked_reply = call_as(principal, &store, &ledger, tracked("r1")).await;
        assert_eq!(shown(&tracked_reply), all, "{principal}: {tracked_reply}");
        let again = call_as(principal, &store, &ledger, tracked("r2")).await;
        assert!(shown(&again).is_empty(), "{principal} holds them: {again}");
    }
    for principal in ["bob-gr", "anonymous"] {
        let ledger = DeliveredLedger::default();
        report_as(principal, &ledger, EpochStart::Startup);
        for extra in [json!({}), tracked("r1"), json!({"max_bytes": 1})] {
            let reply = call_as(principal, &store, &ledger, extra).await;
            assert_eq!(reply["ok"], json!(true));
            let encoded = reply.to_string();
            assert!(
                !encoded.contains("secret")
                    && !encoded.contains(SECRET_PROJ)
                    && !encoded.contains(SECRET_GLOBAL),
                "{principal}: {encoded}"
            );
        }
        let reply = call_as(principal, &store, &DeliveredLedger::default(), json!({})).await;
        assert_eq!(shown(&reply), strings(&["gr-1"]), "{principal}: {reply}");
    }
}

/// The row-owner path apart from the "owner" principal: a restricted
/// rule owned by `carol`, not on its access list, reaches carol (its
/// owner) and not bob.
#[tokio::test]
async fn golden_rules_row_owner_reads_restricted_rule() {
    let (_tmp, store) = temp_store().await;
    pinned(&store, "gr-1", "open rule").await;
    let payload = MemoryPayload {
        content: "CAROL-OWNED-RULE".to_string(),
        user_id: "carol".to_string(),
        memory_type: "rule".to_string(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata: json!({"pinned": true, "visible_to": ["alice-gr"]}),
    };
    store
        .upsert(NS, "gr-carol", vec![0.5f32; 4], payload)
        .await
        .expect("seed row");
    let reply = call_as("carol", &store, &DeliveredLedger::default(), json!({})).await;
    assert_eq!(shown(&reply), strings(&["gr-1", "gr-carol"]), "{reply}");
    let reply = call_as("bob-gr", &store, &DeliveredLedger::default(), json!({})).await;
    assert_eq!(shown(&reply), strings(&["gr-1"]), "{reply}");
    assert!(!reply.to_string().contains("CAROL"), "{reply}");
}

/// For one principal, the trigger and claim pick the same rules in the
/// same order, and leave out the same ones.
#[tokio::test]
async fn golden_rules_claim_and_trigger_agree_per_principal() {
    let (_tmp, store) = temp_store().await;
    pinned(&store, "gr-1", "open rule").await;
    let alice_only = |pinned: bool| {
        let mut meta = json!({"visible_to": ["alice-gr"]});
        if pinned {
            meta["pinned"] = json!(true);
        }
        meta
    };
    let big = sized("SECRET-BIG-", 4000);
    put(&store, NS, "gr-secret", "rule", &big, alice_only(true)).await;
    put(
        &store,
        NS,
        "gr-open-2",
        "rule",
        &sized("o", 3000),
        json!({"pinned": true}),
    )
    .await;
    let global_big = sized("SECRET-GLOBAL-", 4000);
    put(
        &store,
        "global",
        "g-secret",
        "rule",
        &global_big,
        alice_only(false),
    )
    .await;
    global_rule(&store, "g-1", "RULE: global open").await;
    let payload = MemoryPayload {
        content: "implement feature".to_string(),
        user_id: "owner".to_string(),
        memory_type: "task".to_string(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata: json!({}),
    };
    let as_strings = |v: &Value| -> Vec<String> {
        v.as_array()
            .into_iter()
            .flatten()
            .map(|e| e.as_str().map_or_else(|| e["id"].as_str().unwrap(), |s| s))
            .map(str::to_string)
            .collect()
    };
    for principal in ["alice-gr", "bob-gr", "admin", "owner", "anonymous"] {
        let (ctx, _) = crate::task::build_task_graph_context_with_delivery_for_principal(
            &store,
            NS,
            "task-1",
            &[0.1f32; 4],
            &payload,
            None,
            principal,
        )
        .await;
        let claim_shown = as_strings(&ctx["golden_rules"]);
        let claim_omitted = as_strings(&ctx["golden_rules_omitted"]);
        let reply = call_as(principal, &store, &DeliveredLedger::default(), json!({})).await;
        assert_eq!(shown(&reply), claim_shown, "{principal}: {reply}");
        assert_eq!(not_shown(&reply), claim_omitted, "{principal}: {reply}");
        let sees_secret = claim_shown
            .iter()
            .chain(&claim_omitted)
            .any(|id| id.contains("secret"));
        assert_eq!(
            sees_secret,
            matches!(principal, "alice-gr" | "admin" | "owner"),
            "{principal}: {ctx}"
        );
    }
}

/// A failed read under a principal that may read restricted rules still
/// answers the fixed error and records nothing.
#[tokio::test]
async fn golden_rules_failed_read_for_principal_records_nothing() {
    let (_tmp, inner) = store_with_restricted().await;
    let alice = "alice-gr";
    for failing in ["global", NS] {
        let ledger = DeliveredLedger::default();
        report_as(alice, &ledger, EpochStart::Startup);
        let fs = FailStore::wrap(inner.clone());
        if failing == "global" {
            fs.fail_list.lock().unwrap().insert("global".to_string());
        } else {
            fs.fail_pinned.lock().unwrap().insert(NS.to_string());
        }
        let store: Arc<dyn VectorStore> = Arc::new(fs);
        let failed = call_as(alice, &store, &ledger, tracked("r1")).await;
        assert_eq!(
            failed,
            json!({
                "ok": false,
                "error": "Golden Rules could not be read",
                "give_backs_applied": true,
                "trigger": "golden_rules"
            }),
            "{failing}"
        );
        let next = call_as(alice, &inner, &ledger, tracked("r2")).await;
        assert_eq!(
            shown(&next),
            strings(&["gr-1", "gr-secret", "g-secret"]),
            "{failing}"
        );
    }
}

/// Metadata that fails closed today (a `visible_to` that is not an
/// array) is left out exactly as the shared collector leaves it out.
#[tokio::test]
async fn golden_rules_malformed_restricted_row() {
    let (_tmp, store) = temp_store().await;
    pinned(&store, "gr-1", "open rule").await;
    let meta = json!({"pinned": true, "visible_to": "alice-gr"});
    put(&store, NS, "gr-bad", "rule", "MALFORMED-ACL-TEXT", meta).await;
    let collected: Vec<String> = rows(&store).await.into_iter().map(|r| r.id).collect();
    assert_eq!(collected, strings(&["gr-1"]));
    let ledger = DeliveredLedger::default();
    let reply = call(&store, &ledger, json!({"max_bytes": 1})).await;
    let encoded = reply.to_string();
    assert!(
        !encoded.contains("gr-bad") && !encoded.contains("MALFORMED"),
        "{encoded}"
    );
    let reply = call(&store, &ledger, json!({})).await;
    assert_eq!(shown(&reply), collected);
}

/// Case variants share one scope. A restricted row counts toward which
/// spelling resolution picks (existing behavior), never toward the reply.
#[tokio::test]
async fn golden_rules_case_variant_scope() {
    let (_tmp, store) = temp_store().await;
    pinned(&store, "gr-1", "one").await;
    let ledger = started();
    let upper = merged(tracked("r1"), json!({"namespace": NS.to_uppercase()}));
    let reply = call(&store, &ledger, upper).await;
    assert_ok(&reply, true);
    assert_eq!(shown(&reply), strings(&["gr-1"]));
    assert!(shown(&call(&store, &ledger, tracked("r2")).await).is_empty());

    store.init("Ab").await.unwrap();
    store.init("aB").await.unwrap();
    let pin = json!({"pinned": true});
    put(&store, "Ab", "ab-1", "rule", "Ab one", pin.clone()).await;
    put(&store, "Ab", "ab-2", "rule", "Ab two", pin.clone()).await;
    put(&store, "aB", "aB-1", "rule", "aB one", pin).await;
    for n in 0..2 {
        let meta = json!({"pinned": true, "visible_to": ["alice-gr"]});
        let id = format!("aB-secret-{n}");
        put(&store, "aB", &id, "rule", &format!("SECRET {n}"), meta).await;
    }
    let ledger = DeliveredLedger::default();
    let reply = call(&store, &ledger, json!({"namespace": "ab"})).await;
    assert_eq!(
        shown(&reply),
        strings(&["aB-1"]),
        "restricted rows tipped it"
    );
    assert!(!reply.to_string().contains("SECRET"));
}

/// A failed catalog or candidate read during namespace resolution
/// answers the fixed error and records nothing: never a selection from
/// a guessed namespace.
#[tokio::test]
async fn golden_rules_resolution_fallbacks() {
    let (_tmp, inner) = temp_store().await;
    pinned(&inner, "gr-1", "project one").await;
    global_rule(&inner, "g-1", "RULE: global one").await;
    for ns in ["Ab", "aB"] {
        inner.init(ns).await.unwrap();
    }
    let pin = json!({"pinned": true});
    put(&inner, "Ab", "ab-1", "rule", "Ab one", pin.clone()).await;
    put(&inner, "aB", "aB-1", "rule", "aB one", pin).await;
    put(&inner, "aB", "aB-2", "fact", "aB extra", json!({})).await;
    let failed = json!({
        "ok": false,
        "error": "Golden Rules could not be read",
        "give_backs_applied": true,
        "trigger": "golden_rules"
    });
    let ab_scope = SessionScope::new("ab", "s1", None);

    // Catalog failure, for an exact spelling and a case variant.
    for namespace in [NS.to_string(), NS.to_uppercase()] {
        let ledger = started();
        let mut fs = FailStore::wrap(inner.clone());
        fs.fail_namespaces = true;
        let store: Arc<dyn VectorStore> = Arc::new(fs);
        let args = merged(tracked("r1"), json!({"namespace": namespace}));
        assert_eq!(call(&store, &ledger, args).await, failed, "{namespace}");
        let next = call(&inner, &ledger, tracked("r2")).await;
        assert_eq!(shown(&next), strings(&["gr-1", "g-1"]), "{namespace}");
    }

    // aB holds more and wins; any failed candidate read is an error.
    let reply = call(
        &inner,
        &DeliveredLedger::default(),
        json!({"namespace": "ab"}),
    )
    .await;
    assert_eq!(shown(&reply), strings(&["aB-1", "g-1"]));
    for failing in [vec!["aB"], vec!["aB", "Ab"]] {
        let ledger = DeliveredLedger::default();
        ledger.begin_session_epoch(&ab_scope, EpochStart::Startup);
        let fs = FailStore::wrap(inner.clone());
        fs.fail_list
            .lock()
            .unwrap()
            .extend(failing.iter().map(|n| n.to_string()));
        let store: Arc<dyn VectorStore> = Arc::new(fs);
        let args = merged(tracked("r1"), json!({"namespace": "ab"}));
        assert_eq!(call(&store, &ledger, args).await, failed, "{failing:?}");
        let args = merged(tracked("r2"), json!({"namespace": "ab"}));
        let next = call(&inner, &ledger, args).await;
        assert_eq!(shown(&next), strings(&["aB-1", "g-1"]), "{failing:?}");
    }
}

/// The plugins compare a brief's row with this trigger's text: a rule with a
/// banner must read the same in both, or a subagent gets it twice.
#[tokio::test]
async fn a_brief_row_shows_the_text_that_the_trigger_sends() {
    let (_tmp, store) = temp_store().await;
    for (id, meta) in [
        ("plain", json!({"pinned": true})),
        (
            "bounded",
            json!({"pinned": true, "not_definition": BANNER_META}),
        ),
    ] {
        let text = format!("Ship {id}.\nThen rest.");
        put(&store, NS, id, "rule", &text, meta).await;
    }
    let reply = call(&store, &DeliveredLedger::default(), json!({})).await;
    let section = crate::task::format_golden_rules_section(&rows(&store).await);
    let sent = reply["golden_rules"].as_array().unwrap();
    assert_eq!(sent.len(), 2, "{reply}");
    for rule in sent {
        let text = rule["text"].as_str().unwrap().replace('\n', " ");
        let row = format!("  - [rule] `{}`: {text}", rule["id"].as_str().unwrap());
        assert!(section.lines().any(|line| line == row), "{row}\n{section}");
    }
    assert_eq!(section.matches(BANNER_META).count(), 1, "{section}");
}
