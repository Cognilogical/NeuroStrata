use super::*;

#[test]
fn bound_neighbor_metadata_preserves_capc_fields_and_bounds_bulky_metadata() {
    let meta = serde_json::json!({
        "deprecation": {
            "status": "deprecated",
            "superseded_by": "mem-77",
            "reason": "replaced by the new neighbor",
            "effective_at": 1700000000
        },
        "not_definition": "not for rootless sockets",
        "governs": ["NeuroStrata::src/lib.rs"],
        "bulky_payload": "x".repeat(LadybugStore::MAX_NEIGHBOR_METADATA_BYTES * 4),
    });
    let (bounded, truncated) = LadybugStore::bound_neighbor_metadata(meta);
    assert!(truncated, "oversized metadata must be flagged truncated");
    assert_eq!(
        bounded["deprecation"]["superseded_by"],
        serde_json::json!("mem-77"),
        "deprecation must survive truncation: {bounded}"
    );
    assert_eq!(
        bounded["deprecation"]["reason"],
        serde_json::json!("replaced by the new neighbor"),
        "deprecation reason must survive truncation: {bounded}"
    );
    assert_eq!(
        bounded["not_definition"],
        serde_json::json!("not for rootless sockets"),
        "not_definition must survive truncation: {bounded}"
    );
    assert!(
        bounded.get("bulky_payload").is_none(),
        "unrelated bulky metadata must be dropped: {bounded}"
    );
    assert_eq!(bounded["truncated"], serde_json::json!(true));
    let byte_len = serde_json::to_string(&bounded)
        .expect("serialize bounded")
        .len();
    assert!(
        byte_len <= LadybugStore::MAX_NEIGHBOR_METADATA_BYTES,
        "bounded metadata must stay within budget: {byte_len}"
    );
}

/// `ast_neighborhood_for_file` bundles 1-hop `DEPENDS_ON`/`RELATES_TO`
/// neighbors (both directions) plus `SUPERSEDES` targets into
/// `related_memories`, and a compact AST neighborhood
/// (`symbols`/`callers`/`callees`/`imports`/`importers`/`blast_radius_count`)
/// into `ast_summary` (Enhancement 4).
#[tokio::test]
async fn ast_neighborhood_for_file_bundles_related_and_ast_summary() {
    let dir = std::env::temp_dir().join(format!("ast-nb-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let store = LadybugStore::for_testing(&dir, 4).expect("open temp database");
    store.init("probe").await.expect("create the schema");

    let seed = |id: &str, location: &str, memory_type: &str, metadata: &str| {
        format!(
                "CREATE (m:Memory {{id: '{}', namespace: 'probe', content: 'c', user_id: 'u', memory_type: '{}', agent_name: 'a', location: '{}', location_lines: '', metadata: '{}', embedding: [0.0,0.0,0.0,0.0]}})",
                escape_ladybug_string(id),
                memory_type,
                escape_ladybug_string(location),
                escape_ladybug_string(metadata)
            )
    };
    let edge = |rel: &str, a: &str, b: &str| {
        format!(
                "MERGE (a:Memory {{id: '{}'}}), (b:Memory {{id: '{}'}}) MERGE (a)-[r:{} {{source: 'test', valid_from: 0, valid_to: 0, generation: 0, extractor: 'test', evidence_id: 'e', origin: 'local'}}]->(b)",
                escape_ladybug_string(a),
                escape_ladybug_string(b),
                rel
            )
    };

    let rows = [
        seed(
            "mem-rule-a",
            "src/lib.rs",
            "rule",
            r#"{"superseded_by": "mem-rule-c"}"#,
        ),
        seed("mem-rule-b", "src/lib.rs", "fact", "{}"),
        seed(
            "mem-file",
            "src/lib.rs",
            "file",
            r#"{"imports": ["pkg/other.rs", "src/lib.rs"]}"#,
        ),
        seed("mem-sym-foo", "src/lib.rs#function:foo@1", "symbol", "{}"),
        seed("mem-sym-bar", "src/lib.rs#function:bar@2", "symbol", "{}"),
        seed("mem-sym-x", "other.rs#function:x@3", "symbol", "{}"),
        seed("mem-rule-c", "src/lib.rs", "rule", "{}"),
    ];
    for row in rows {
        store
            .with_conn(move |conn| {
                conn.query(&row)?;
                Ok(())
            })
            .await
            .expect("seed node");
    }
    for (rel, a, b) in [
        ("DEPENDS_ON", "mem-rule-a", "mem-sym-foo"),
        ("DEPENDS_ON", "mem-sym-foo", "mem-sym-bar"),
        ("DEPENDS_ON", "mem-sym-x", "mem-sym-foo"),
        ("RELATES_TO", "mem-rule-b", "mem-sym-bar"),
        ("RELATES_TO", "mem-sym-x", "mem-rule-b"),
    ] {
        store
            .with_conn(move |conn| {
                conn.query(&edge(rel, a, b))?;
                Ok(())
            })
            .await
            .expect("seed edge");
    }

    let (related, summary) = store
        .ast_neighborhood_for_file(
            "probe",
            None,
            "src/lib.rs",
            &["mem-rule-a".to_string(), "mem-rule-b".to_string()],
        )
        .await
        .expect("neighborhood summary");

    // related_memories: 1-hop neighbors both directions + SUPERSEDES.
    let related_ids: Vec<&str> = related
        .iter()
        .map(|v| v.get("id").and_then(|v| v.as_str()).unwrap())
        .collect();
    assert_eq!(
        related.len(),
        4,
        "exactly four related memories: {related:?}"
    );
    assert!(
        related_ids.contains(&"mem-sym-foo"),
        "DEPENDS_ON outgoing: {related:?}"
    );
    assert!(
        related_ids.contains(&"mem-sym-bar"),
        "RELATES_TO outgoing: {related:?}"
    );
    assert!(
        related_ids.contains(&"mem-sym-x"),
        "RELATES_TO incoming: {related:?}"
    );
    assert!(
        related_ids.contains(&"mem-rule-c"),
        "SUPERSEDES target: {related:?}"
    );
    let dep_foo = related
        .iter()
        .find(|v| v.get("id").and_then(|v| v.as_str()) == Some("mem-sym-foo"))
        .unwrap();
    assert_eq!(
        dep_foo.get("relation").and_then(|v| v.as_str()),
        Some("DEPENDS_ON")
    );
    assert_eq!(
        dep_foo.get("direction").and_then(|v| v.as_str()),
        Some("outgoing")
    );

    // ast_summary.
    let sym_ids: Vec<&str> = summary
        .get("symbols")
        .and_then(|v| v.as_array())
        .unwrap()
        .iter()
        .map(|v| v.get("id").and_then(|v| v.as_str()).unwrap())
        .collect();
    assert_eq!(sym_ids.len(), 2, "two file symbols: {sym_ids:?}");
    assert!(sym_ids.contains(&"mem-sym-foo"));
    assert!(sym_ids.contains(&"mem-sym-bar"));

    let caller_ids: Vec<&str> = summary
        .get("callers")
        .and_then(|v| v.as_array())
        .unwrap()
        .iter()
        .map(|v| v.get("id").and_then(|v| v.as_str()).unwrap())
        .collect();
    // mem-rule-a names its replacement, so it is retired and no longer
    // counts as a caller, though its SUPERSEDES target is still related.
    assert_eq!(
        caller_ids.len(),
        2,
        "callers depend on file symbols: {caller_ids:?}"
    );
    assert!(!caller_ids.contains(&"mem-rule-a"));
    assert!(caller_ids.contains(&"mem-sym-foo"));
    assert!(caller_ids.contains(&"mem-sym-x"));

    let callee_ids: Vec<&str> = summary
        .get("callees")
        .and_then(|v| v.as_array())
        .unwrap()
        .iter()
        .map(|v| v.get("id").and_then(|v| v.as_str()).unwrap())
        .collect();
    assert_eq!(
        callee_ids.len(),
        1,
        "callees are file symbols' targets: {callee_ids:?}"
    );
    assert!(callee_ids.contains(&"mem-sym-bar"));

    let import_paths: Vec<&str> = summary
        .get("imports")
        .and_then(|v| v.as_array())
        .unwrap()
        .iter()
        .map(|v| v.get("path").and_then(|v| v.as_str()).unwrap())
        .collect();
    assert!(import_paths.contains(&"pkg/other.rs"));
    assert!(import_paths.contains(&"src/lib.rs"));

    let imp_ids: Vec<&str> = summary
        .get("importers")
        .and_then(|v| v.as_array())
        .unwrap()
        .iter()
        .map(|v| v.get("id").and_then(|v| v.as_str()).unwrap())
        .collect();
    assert!(imp_ids.is_empty(), "no importers: {imp_ids:?}");

    // Seven: the retired mem-rule-a caller no longer counts.
    assert_eq!(
        summary.get("blast_radius_count").and_then(|v| v.as_u64()),
        Some(7),
        "blast radius: {summary}"
    );
    assert_eq!(
        summary.get("truncated").and_then(|v| v.as_bool()),
        Some(false),
        "small neighborhood is not truncated: {summary}"
    );
    assert_eq!(
        summary
            .get("related_memories_truncated")
            .and_then(|v| v.as_bool()),
        Some(false),
        "small related_memories is not truncated: {summary}"
    );

    // Seed high-fan-out neighbors exceeding MAX_RELATED_MEMORIES and MAX_AST_COLLECTION_ITEMS
    // with oversized content to verify query/node and content budgets + truncation indicators.
    let long_content = "x".repeat(LadybugStore::MAX_NEIGHBOR_CONTENT_CHARS + 50);
    for i in 0..25 {
        let rel_id = format!("mem-fanout-rel-{i}");
        let caller_id = format!("mem-fanout-caller-{i}");
        let create_rel = format!(
                "CREATE (m:Memory {{id: '{rel_id}', namespace: 'probe', content: '{long_content}', user_id: 'u', memory_type: 'fact', agent_name: 'a', location: 'other.rs', location_lines: '', metadata: '{{}}', embedding: [0.0,0.0,0.0,0.0]}})"
            );
        let create_caller = format!(
                "CREATE (m:Memory {{id: '{caller_id}', namespace: 'probe', content: '{long_content}', user_id: 'u', memory_type: 'symbol', agent_name: 'a', location: 'caller.rs#function:c{i}@1', location_lines: '', metadata: '{{}}', embedding: [0.0,0.0,0.0,0.0]}})"
            );
        let edge_rel = edge("RELATES_TO", "mem-rule-a", &rel_id);
        let edge_caller = edge("DEPENDS_ON", &caller_id, "mem-sym-foo");
        store
            .with_conn(move |conn| {
                conn.query(&create_rel)?;
                conn.query(&create_caller)?;
                conn.query(&edge_rel)?;
                conn.query(&edge_caller)?;
                Ok(())
            })
            .await
            .expect("seed fanout");
    }

    let (related_capped, summary_capped) = store
        .ast_neighborhood_for_file(
            "probe",
            None,
            "src/lib.rs",
            &["mem-rule-a".to_string(), "mem-rule-b".to_string()],
        )
        .await
        .expect("capped neighborhood summary");
    assert_eq!(
        related_capped.len(),
        LadybugStore::MAX_RELATED_MEMORIES,
        "related_memories capped at MAX_RELATED_MEMORIES"
    );
    assert_eq!(
        summary_capped
            .get("related_memories_truncated")
            .and_then(|v| v.as_bool()),
        Some(true),
        "related_memories_truncated set on fanout overflow: {summary_capped}"
    );
    assert_eq!(
        summary_capped.get("truncated").and_then(|v| v.as_bool()),
        Some(true),
        "ast_summary.truncated set on callers overflow: {summary_capped}"
    );
    assert_eq!(
        summary_capped
            .get("callers")
            .and_then(|v| v.as_array())
            .map(|a| a.len()),
        Some(LadybugStore::MAX_AST_COLLECTION_ITEMS),
        "callers capped at MAX_AST_COLLECTION_ITEMS"
    );
    assert!(
        related_capped
            .iter()
            .any(|v| v.get("truncated").and_then(|b| b.as_bool()) == Some(true)),
        "oversized neighbor content is truncated with indicator"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
