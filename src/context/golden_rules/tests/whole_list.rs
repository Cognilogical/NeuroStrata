//! The `whole_list` request.

use super::*;

async fn five_large_rules() -> (tempfile::TempDir, Arc<dyn VectorStore>) {
    let (tmp, store) = temp_store().await;
    for i in 1..=5 {
        let id = format!("r{i}");
        pinned(&store, &id, &sized(&id, 2000)).await;
    }
    (tmp, store)
}

fn assert_whole_list_refused(reply: &Value, field: &str) {
    assert_eq!(reply["ok"], json!(false), "{reply}");
    let error = reply["error"].as_str().expect("error");
    assert!(error.contains("whole_list"), "{reply}");
    assert!(error.contains(field), "{reply}");
    assert!(reply.get("whole_list").is_none(), "{reply}");
}

#[tokio::test]
async fn whole_list_returns_every_rule_past_the_budget() {
    let (_tmp, store) = five_large_rules().await;
    let listed: Vec<String> = rows(&store).await.iter().map(|r| r.id.clone()).collect();
    assert_eq!(listed.len(), 5);
    let reply = call(
        &store,
        &started(),
        json!({"stateless": true, "whole_list": true}),
    )
    .await;
    assert_ok(&reply, false);
    assert_eq!(shown(&reply), listed);
    assert!(not_shown(&reply).is_empty(), "{reply}");
    assert_eq!(reply["whole_list"], json!(true), "{reply}");
    for rule in reply["golden_rules"].as_array().expect("rules") {
        assert_eq!(rule["text"].as_str().expect("text").len(), 2000, "{rule}");
    }
}

/// Naming a session does not make the call tracked: a later tracked call
/// still owes every rule.
#[tokio::test]
async fn whole_list_with_a_session_records_nothing() {
    let (_tmp, store) = three_rules().await;
    let ledger = started();
    let listed = call(
        &store,
        &ledger,
        merged(
            tracked("r1"),
            json!({"stateless": true, "whole_list": true}),
        ),
    )
    .await;
    assert_ok(&listed, false);
    assert_eq!(shown(&listed).len(), 3, "{listed}");
    let next = call(&store, &ledger, tracked("r2")).await;
    assert_eq!(shown(&next), shown(&listed), "{next}");
}

#[tokio::test]
async fn whole_list_hides_a_restricted_rule() {
    let (_tmp, store) = store_with_restricted().await;
    let ledger = DeliveredLedger::default();
    let list = json!({"stateless": true, "whole_list": true});
    let reply = call_as("bob-gr", &store, &ledger, list.clone()).await;
    assert_eq!(shown(&reply), strings(&["gr-1"]), "{reply}");
    let encoded = reply.to_string();
    assert!(
        !encoded.contains("secret")
            && !encoded.contains(SECRET_PROJ)
            && !encoded.contains(SECRET_GLOBAL),
        "{encoded}"
    );
    let reply = call_as("alice-gr", &store, &ledger, list).await;
    assert_eq!(shown(&reply).len(), 3, "{reply}");
}

#[tokio::test]
async fn whole_list_needs_stateless() {
    let (_tmp, store) = temp_store().await;
    for extra in [
        json!({"whole_list": true}),
        json!({"whole_list": true, "stateless": false}),
    ] {
        let reply = call(&store, &started(), extra).await;
        assert_whole_list_refused(&reply, "stateless");
    }
}

#[tokio::test]
async fn whole_list_refuses_max_bytes() {
    let (_tmp, store) = temp_store().await;
    let extra = json!({"stateless": true, "whole_list": true, "max_bytes": 6500});
    let reply = call(&store, &started(), extra).await;
    assert_whole_list_refused(&reply, "max_bytes");
}

#[tokio::test]
async fn whole_list_must_be_a_boolean() {
    let (_tmp, store) = temp_store().await;
    for bad in [json!("yes"), json!(1), Value::Null] {
        let extra = json!({"stateless": true, "whole_list": bad});
        let reply = call(&store, &started(), extra).await;
        assert_whole_list_refused(&reply, "boolean");
    }
}

#[tokio::test]
async fn without_whole_list_the_reply_is_unchanged() {
    let (_tmp, store) = five_large_rules().await;
    for extra in [
        json!({"stateless": true}),
        json!({"stateless": true, "whole_list": false}),
        // Asked for, but a give-back reads no list to apply it to.
        json!({"stateless": true, "whole_list": true, "give_back_only": true}),
    ] {
        let reply = call(&store, &started(), extra).await;
        assert_ok(&reply, false);
        assert!(reply.get("whole_list").is_none(), "{reply}");
    }
    let reply = call(&store, &started(), json!({"stateless": true})).await;
    assert_eq!(shown(&reply).len(), 3, "{reply}");
    assert_eq!(not_shown(&reply).len(), 2, "{reply}");
}
