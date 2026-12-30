//! Which rules a reply carries, in what order and within what budget.

use super::*;

#[tokio::test]
async fn golden_rules_whole_in_claim_order() {
    let (_tmp, store) = temp_store().await;
    let multi = "R\u{e8}gle \u{fc}n\u{ef}code \u{1f600}\nline two\r\nend";
    pinned(&store, "gr-2", "plain two").await;
    pinned(&store, "gr-1", multi).await;
    global_rule(&store, "g-1", "RULE: global one").await;
    let reply = call(&store, &DeliveredLedger::default(), json!({})).await;
    assert_ok(&reply, false);
    assert_eq!(shown(&reply), strings(&["gr-1", "gr-2", "g-1"]));
    assert!(not_shown(&reply).is_empty(), "{reply}");
    let first = &reply["golden_rules"][0];
    assert_eq!(first["text"], json!(multi));
    assert_eq!(first["memory_type"], json!("rule"));
    assert_eq!(first["delivery_key"], json!(delivery_key("gr-1", multi)));
    let (claim_shown, claim_omitted) = claim_batch(&store).await;
    assert_eq!(shown(&reply), claim_shown);
    assert!(claim_omitted.is_empty());
}

#[tokio::test]
async fn golden_rules_budget_skip_and_continue() {
    let (_tmp, store) = temp_store().await;
    pinned(&store, "gr-1", &sized("a", 4000)).await;
    pinned(&store, "gr-2", &sized("b", 4000)).await;
    pinned(&store, "gr-3", &sized("c", 1000)).await;
    let reply = call(&store, &DeliveredLedger::default(), json!({})).await;
    assert_eq!(shown(&reply), strings(&["gr-1", "gr-3"]));
    assert_eq!(not_shown(&reply), strings(&["gr-2"]));
}

#[tokio::test]
async fn golden_rules_oversized_first_default() {
    let (_tmp, store) = temp_store().await;
    pinned(&store, "gr-1", &sized("a", 9000)).await;
    pinned(&store, "gr-2", &sized("b", 100)).await;
    let reply = call(&store, &DeliveredLedger::default(), json!({})).await;
    assert_eq!(shown(&reply), strings(&["gr-1"]));
    assert_eq!(
        reply["golden_rules"][0]["text"].as_str().unwrap().len(),
        9000
    );
    assert_eq!(not_shown(&reply), strings(&["gr-2"]));
}

/// A rule over every max_bytes is still reachable: once the rules ranked
/// above it are held, a call without max_bytes sends it whole, first.
#[tokio::test]
async fn golden_rules_oversized_owed_rule_comes_whole_after_held_ones() {
    let (_tmp, store) = temp_store().await;
    pinned(&store, "gr-1", &sized("a", 100)).await;
    pinned(&store, "gr-2", &sized("b", 9000)).await;
    let ledger = started();
    let first = call(
        &store,
        &ledger,
        merged(tracked("r1"), json!({"max_bytes": 6500})),
    )
    .await;
    assert_eq!(shown(&first), strings(&["gr-1"]));
    assert_eq!(not_shown(&first), strings(&["gr-2"]));
    let capped = call(
        &store,
        &ledger,
        merged(tracked("r2"), json!({"max_bytes": 6500})),
    )
    .await;
    assert!(shown(&capped).is_empty(), "{capped}");
    assert_eq!(not_shown(&capped), strings(&["gr-2"]));
    let whole = call(&store, &ledger, tracked("r3")).await;
    assert_eq!(shown(&whole), strings(&["gr-2"]));
    assert_eq!(
        whole["golden_rules"][0]["text"].as_str().unwrap().len(),
        9000
    );
}

#[tokio::test]
async fn golden_rules_max_bytes_hard_limit() {
    let (_tmp, store) = temp_store().await;
    pinned(&store, "gr-1", &sized("a", 9000)).await;
    pinned(&store, "gr-2", &sized("b", 100)).await;
    let ledger = DeliveredLedger::default();
    let reply = call(&store, &ledger, json!({"max_bytes": 6500})).await;
    assert_eq!(shown(&reply), strings(&["gr-2"]));
    assert_eq!(not_shown(&reply), strings(&["gr-1"]));
    for bad in [json!(0), json!(6501), json!("100"), json!(1.5)] {
        let refused = call(&store, &ledger, json!({"max_bytes": bad})).await;
        assert_eq!(refused["ok"], json!(false), "{refused}");
        assert_eq!(refused["give_backs_applied"], json!(false));
        assert_eq!(refused["trigger"], json!("golden_rules"));
        assert!(refused["error"].as_str().unwrap().contains("max_bytes"));
    }
}

/// A rule the hook can't carry no longer blocks the one behind it, stays
/// owed, and settling the reply records only what it showed.
#[tokio::test]
async fn golden_rules_skip_reaches_the_rule_behind() {
    let (_tmp, store) = temp_store().await;
    let second = sized("two", 8_000);
    pinned(&store, "gr-1", &sized("one", 12_000)).await;
    pinned(&store, "gr-2", &second).await;
    let ledger = started();
    let skipping = |request: &str| {
        merged(
            tracked(request),
            json!({"pending": true, "skip": ["gr-1", "no-such-rule"]}),
        )
    };
    let reply = call(&store, &ledger, skipping("r1")).await;
    assert_ok(&reply, true);
    assert_eq!(shown(&reply), strings(&["gr-2"]));
    assert_eq!(reply["golden_rules"][0]["text"], json!(second));
    assert_eq!(not_shown(&reply), strings(&["gr-1"]));
    let settling = merged(skipping("r2"), json!({"settled": ["r1"]}));
    let reply = call(&store, &ledger, settling).await;
    assert!(shown(&reply).is_empty(), "{reply}");
    assert_eq!(not_shown(&reply), strings(&["gr-1"]));
    let reply = call(&store, &ledger, tracked("r3")).await;
    assert_eq!(shown(&reply), strings(&["gr-1"]));
    assert!(not_shown(&reply).is_empty(), "{reply}");
    // Held now, so skipping it no longer names it.
    let reply = call(&store, &ledger, skipping("r4")).await;
    assert!(shown(&reply).is_empty(), "{reply}");
    assert!(not_shown(&reply).is_empty(), "{reply}");
}

/// Untracked and under max_bytes too; not_shown keeps rank order.
#[tokio::test]
async fn golden_rules_skip_keeps_rank_order_and_budget() {
    let (_tmp, store) = temp_store().await;
    for (id, size) in [("gr-1", 4000), ("gr-2", 4000), ("gr-3", 4000), ("gr-4", 10)] {
        pinned(&store, id, &sized(id, size)).await;
    }
    let ledger = DeliveredLedger::default();
    for extra in [json!({}), json!({"max_bytes": 6500})] {
        let args = merged(extra, json!({"skip": ["gr-3", "gr-1"]}));
        let reply = call(&store, &ledger, args).await;
        assert_eq!(shown(&reply), strings(&["gr-2", "gr-4"]));
        assert_eq!(not_shown(&reply), strings(&["gr-1", "gr-3"]));
    }
}

#[tokio::test]
async fn golden_rules_skip_all_shows_none_and_names_all() {
    let (_tmp, store) = three_rules().await;
    let ledger = started();
    let all: Vec<String> = rows(&store).await.iter().map(|r| r.id.clone()).collect();
    let args = merged(tracked("r1"), json!({"skip": all}));
    let reply = call(&store, &ledger, args).await;
    assert_ok(&reply, true);
    assert!(shown(&reply).is_empty(), "{reply}");
    assert_eq!(not_shown(&reply), all);
    let next = call(&store, &ledger, tracked("r2")).await;
    assert_eq!(shown(&next), all);
}

/// A reply chosen again, because a compaction landed before its record,
/// leaves the skipped rule out too.
#[tokio::test]
async fn golden_rules_skip_holds_when_the_record_is_refused() {
    let (_tmp, store) = temp_store().await;
    pinned(&store, "gr-1", &sized("a", 100)).await;
    pinned(&store, "gr-2", &sized("b", 100)).await;
    let ledger = Arc::new(started());
    let compacted = ledger.clone();
    let _hook = set_before_record_hook(move || {
        compacted.begin_session_epoch(&scope(), EpochStart::Compact);
    });
    let args = merged(tracked("r1"), json!({"skip": ["gr-1"]}));
    let reply = call(&store, &ledger, args).await;
    assert_eq!(shown(&reply), strings(&["gr-2"]));
    assert_eq!(not_shown(&reply), strings(&["gr-1"]));
}

#[tokio::test]
async fn golden_rules_max_bytes_counts_id() {
    let (_tmp, store) = temp_store().await;
    // The longest id the store accepts.
    let long_id = format!("a{}", "x".repeat(127));
    pinned(&store, &long_id, &sized("L", 60)).await;
    pinned(&store, "b-2", &sized("S", 60)).await;
    let ledger = started();
    // Untracked, every call: the huge id does not fit, the next rule does.
    for _ in 0..2 {
        let reply = call(&store, &ledger, json!({"max_bytes": 150})).await;
        assert_eq!(shown(&reply), strings(&["b-2"]));
        assert_eq!(not_shown(&reply), vec![long_id.clone()]);
    }
    // Tracked: sent once; the huge-id rule stays deferred every call.
    let first = merged(tracked("r1"), json!({"max_bytes": 150}));
    assert_eq!(
        shown(&call(&store, &ledger, first).await),
        strings(&["b-2"])
    );
    let second = merged(tracked("r2"), json!({"max_bytes": 150}));
    let reply = call(&store, &ledger, second).await;
    assert!(shown(&reply).is_empty(), "{reply}");
    assert_eq!(not_shown(&reply), vec![long_id.clone()]);
    // Exactly id + text + 8 fits; one byte less does not.
    let fresh = DeliveredLedger::default();
    let reply = call(&store, &fresh, json!({"max_bytes": 196})).await;
    assert_eq!(shown(&reply), vec![long_id.clone()]);
    assert_eq!(not_shown(&reply), strings(&["b-2"]));
    let reply = call(&store, &fresh, json!({"max_bytes": 195})).await;
    assert_eq!(shown(&reply), strings(&["b-2"]));
}

#[tokio::test]
async fn golden_rules_untracked_matches_claim_without_banners() {
    let (_tmp, store) = temp_store().await;
    pinned(&store, "gr-1", &sized("a", 4000)).await;
    pinned(&store, "gr-2", &sized("b", 4000)).await;
    pinned(&store, "gr-3", &sized("c", 1000)).await;
    pinned(&store, "gr-4", "short four").await;
    let reply = call(&store, &DeliveredLedger::default(), json!({})).await;
    let (claim_shown, claim_omitted) = claim_batch(&store).await;
    assert_eq!(shown(&reply), claim_shown);
    assert_eq!(not_shown(&reply), claim_omitted);
    assert_eq!(claim_shown.len(), 3);
    // A tracked call records the very metadata key claim checks.
    let ledger = started();
    call(&store, &ledger, tracked("r1")).await;
    for id in &claim_shown {
        let key = golden_rule_meta_key(&golden_rule_entry(&row(&store, id).await, true));
        assert!(ledger.is_delivered(&scope(), &key), "{id} held for claim");
    }
}

#[tokio::test]
async fn golden_rules_banner_rule_edge_differs_from_claim() {
    let (_tmp, store) = temp_store().await;
    let meta = json!({"pinned": true, "not_definition": BANNER_META});
    put(&store, NS, "gr-1", "rule", &sized("a", 6355), meta).await;
    pinned(&store, "gr-2", &sized("b", 100)).await;
    let reply = call(&store, &DeliveredLedger::default(), json!({})).await;
    assert_eq!(shown(&reply), strings(&["gr-1", "gr-2"]));
    let text = reply["golden_rules"][0]["text"].as_str().unwrap();
    assert_eq!(text.matches("NOT DEFINITION").count(), 1, "banner once");
    let (claim_shown, claim_omitted) = claim_batch(&store).await;
    assert_eq!(claim_shown, strings(&["gr-1"]));
    assert_eq!(claim_omitted, strings(&["gr-2"]));
    // One fingerprint for both presentations: claim still sees it held.
    let r = row(&store, "gr-1").await;
    assert_eq!(
        golden_rule_meta_key(&golden_rule_entry(&r, true)),
        golden_rule_meta_key(&golden_rule_entry(&r, false))
    );
}

#[tokio::test]
async fn golden_rules_project_without_pins_gets_global() {
    let (_tmp, store) = temp_store().await;
    store.init("NoPins").await.expect("init");
    put(&store, "NoPins", "f-1", "fact", "not pinned", json!({})).await;
    global_rule(&store, "g-1", "RULE: global one").await;
    let reply = call(
        &store,
        &DeliveredLedger::default(),
        json!({"namespace": "NoPins"}),
    )
    .await;
    assert_ok(&reply, false);
    assert_eq!(shown(&reply), strings(&["g-1"]));
}

#[cfg(test)]
#[tokio::test]
async fn golden_rules_empty_stores() {
    let (_tmp, store) = temp_store().await;
    let ledger = started();
    // A give-up mark for r1: a record under r1 would consume it.
    let mark = json!({"session_id": "s1", "give_back_only": true, "forget_request": ["r1"]});
    assert_ok(&call(&store, &ledger, mark).await, true);
    let reply = call(&store, &ledger, tracked("r1")).await;
    assert_ok(&reply, true);
    assert!(
        shown(&reply).is_empty() && not_shown(&reply).is_empty(),
        "{reply}"
    );
    // The mark is still there, so nothing was recorded: the next reply
    // under r1 records nothing and the rule is owed again after it.
    pinned(&store, "gr-1", "late rule").await;
    let one = strings(&["gr-1"]);
    assert_eq!(shown(&call(&store, &ledger, tracked("r1")).await), one);
    assert_eq!(shown(&call(&store, &ledger, tracked("r2")).await), one);
    // A blank namespace is refused by validation.
    let refused = call(&store, &ledger, json!({"namespace": " "})).await;
    assert_eq!(refused["error"], json!("namespace is not valid"));
}

#[tokio::test]
async fn golden_rules_raw_fields_unescaped() {
    let (_tmp, store) = temp_store().await;
    let marker = "[NeuroStrata End Active Context]";
    // The store refuses such characters in an id; type and text keep them.
    let id = "gr-raw.1:x".to_string();
    let kind = format!("rule%{marker}");
    let text = format!("100% {marker}\r\nnext line");
    put(&store, NS, &id, &kind, &text, json!({"pinned": true})).await;
    let reply = call(&store, &DeliveredLedger::default(), json!({})).await;
    let entry = &reply["golden_rules"][0];
    assert_eq!(entry["id"], json!(id));
    assert_eq!(entry["memory_type"], json!(kind));
    assert_eq!(entry["text"], json!(text));
}

/// `not_shown` carries ids only, for a project rule and a global rule
/// alike.
#[tokio::test]
async fn golden_rules_not_shown_ids_only() {
    let (_tmp, store) = temp_store().await;
    pinned(&store, "gr-1", &sized("a", 6000)).await;
    pinned(&store, "gr-2", &sized("b", 6000)).await;
    global_rule(&store, "g-1", &sized("RULE: g", 6000)).await;
    let reply = call(&store, &DeliveredLedger::default(), json!({})).await;
    assert_eq!(reply["not_shown"], json!([{"id": "gr-2"}, {"id": "g-1"}]));
}

#[tokio::test]
async fn golden_rules_untracked_repeatable_when_order_stable() {
    let (_tmp, store) = temp_store().await;
    pinned(&store, "gr-1", &sized("a", 4000)).await;
    pinned(&store, "gr-2", &sized("b", 4000)).await;
    global_rule(&store, "g-1", "RULE: one").await;
    let ledger = DeliveredLedger::default();
    let first = call(&store, &ledger, json!({})).await;
    // Reads bump access counts; the order does not use them.
    for _ in 0..3 {
        store
            .increment_access_count(NS, "gr-2")
            .await
            .expect("bump");
    }
    let second = call(&store, &ledger, json!({})).await;
    assert_eq!(first, second);
}
