use super::*;
use crate::store::ladybug::tests::common::{
    PROBE_SOURCE, retired_test_payload, retired_test_store,
};
use serde_json::json;

/// #587: relink_edges scopes the mention index to the requested source, so
/// a rule relinked under `src-a` resolves mentions only against `src-a`'s
/// published symbols — a symbol owned by another source stays out of scope.
#[tokio::test]
async fn relink_edges_scopes_mention_detection_to_the_requested_source() {
    let store = retired_test_store().await;

    // src-b publishes a symbol the rule names, at its own generation.
    let sym_b =
        crate::parser::ingest::generation_scoped_id("probe", 1, "src/b.rs#functions:src_b_symbol");
    store
        .upsert(
            "probe",
            &sym_b,
            vec![0.0; 4],
            retired_test_payload("symbol", "auto-ingestor", json!({ "source_key": "src-b" })),
        )
        .await
        .unwrap();
    store.publish_generation("probe", "src-b", 1).await.unwrap();

    // src-a publishes its own, differently-named symbol at generation 1.
    let sym_a =
        crate::parser::ingest::generation_scoped_id("probe", 1, "src/a.rs#functions:src_a_symbol");
    store
        .upsert(
            "probe",
            &sym_a,
            vec![0.0; 4],
            retired_test_payload("symbol", "auto-ingestor", json!({ "source_key": "src-a" })),
        )
        .await
        .unwrap();
    store.publish_generation("probe", "src-a", 1).await.unwrap();

    // A src-a rule names both symbols; only the in-scope one resolves.
    let mut rule = retired_test_payload("rule", "agent", json!({ "source_key": "src-a" }));
    rule.content = "see src_a_symbol and src_b_symbol".into();
    store
        .upsert("probe", "rule-a", vec![0.0; 4], rule)
        .await
        .unwrap();

    store
        .relink_edges("probe", "src-a")
        .await
        .expect("relink on src-a");

    assert!(
        store
            .has_edge("probe", "rule-a", "RELATES_TO", &sym_a)
            .await
            .unwrap(),
        "the in-scope src-a symbol resolves"
    );
    assert!(
        !store
            .has_edge("probe", "rule-a", "RELATES_TO", &sym_b)
            .await
            .unwrap(),
        "the out-of-scope src-b symbol must not resolve"
    );
}

/// #746 F0160: relink and classification deliberately use different
/// generation scopes. Generation numbers are per source, so a
/// namespace-wide pinned set (classification) resolves a source-b target
/// at its active generation, while relink for src-a stays source-scoped
/// (`KnownIds::active`) over src-a's rows and never binds another
/// source's row.
#[tokio::test]
async fn relink_source_scope_and_classification_namespace_pin_disagree_across_sources() {
    let store = retired_test_store().await;

    // Both sources own their own active generation 1; generation numbers
    // are per source, so each symbol is live for its own source.
    let sym_b = crate::parser::ingest::generation_scoped_id("probe", 1, "src/b.rs");
    store
        .upsert(
            "probe",
            &sym_b,
            vec![0.0; 4],
            retired_test_payload("symbol", "auto-ingestor", json!({ "source_key": "src-b" })),
        )
        .await
        .unwrap();
    store.publish_generation("probe", "src-b", 1).await.unwrap();

    let sym_a = crate::parser::ingest::generation_scoped_id("probe", 1, "src/a.rs");
    store
        .upsert(
            "probe",
            &sym_a,
            vec![0.0; 4],
            retired_test_payload("symbol", "auto-ingestor", json!({ "source_key": "src-a" })),
        )
        .await
        .unwrap();
    store.publish_generation("probe", "src-a", 1).await.unwrap();

    // A src-a rule declares the plain target `probe::src/b.rs`, which only
    // src-b's active generation holds. Seed the declaration raw after
    // upsert so the write path's namespace-wide canonicalization cannot
    // materialize the cross-source edge before relink runs.
    store
        .upsert(
            "probe",
            "rule-a",
            vec![0.0; 4],
            retired_test_payload("rule", "agent", json!({ "source_key": "src-a" })),
        )
        .await
        .unwrap();
    store
        .overwrite_row_metadata_for_test(
            "probe",
            "rule-a",
            json!({ "source_key": "src-a", "governs": ["probe::src/b.rs"] }),
        )
        .await
        .unwrap();
    assert!(
        !store
            .has_edge("probe", "rule-a", "GOVERNS", &sym_b)
            .await
            .unwrap(),
        "the seeded rule must start with no materialized edge"
    );

    let memories = store.list("probe", None, None).await.unwrap();
    let active_generations = store.active_generations_public("probe").await.unwrap();
    let target = "probe::src/b.rs";

    // Namespace-wide pinned (classification) resolves src-b's live row.
    let pinned =
        KnownIds::pinned_settled(memories.iter().map(|m| m.id.as_str()), &active_generations);
    assert_eq!(
        pinned.resolve(target).as_deref(),
        Some(sym_b.as_str()),
        "namespace-wide pinned scope resolves another source's active row"
    );

    // Source-scoped active (relink) over src-a's rows cannot reach it.
    let source_a_ids: Vec<&str> = memories
        .iter()
        .filter(|m| row_source_key(&m.payload.metadata).is_none_or(|sk| sk == "src-a"))
        .map(|m| m.id.as_str())
        .collect();
    let source_scoped = KnownIds::active(source_a_ids, 1);
    assert_eq!(
        source_scoped.resolve(target),
        None,
        "source-scoped active scope must not resolve another source's row"
    );

    // Classification (namespace-wide pinned) treats the declaration as
    // materialized against src-b's live row...
    let summary = crate::diagnostic::classify::classify_namespace_targets(
        "probe",
        &memories,
        &active_generations,
    );
    assert_eq!(summary.materialized, 1, "{summary:?}");
    assert_eq!(summary.declared, 0, "{summary:?}");
    assert_eq!(summary.orphaned, 0, "{summary:?}");

    // ...while the chosen policy keeps relink source-scoped: relinking
    // src-a creates no edge into src-b's row.
    store
        .relink_edges("probe", "src-a")
        .await
        .expect("relink src-a");
    assert!(
        !store
            .has_edge("probe", "rule-a", "GOVERNS", &sym_b)
            .await
            .unwrap(),
        "src-a relink must not bind its declaration to src-b's row"
    );
}

/// #587: the mention pass of `relink_edges` is scoped to the requested
/// source. A row explicitly owned by another source keeps its
/// mention-detector edge and its `metadata.mentions` even while `src-a`
/// relinks against its own active symbol index.
#[tokio::test]
async fn relink_edges_preserves_another_sources_mention_edges_and_metadata() {
    let store = retired_test_store().await;

    // src-a publishes an active-generation symbol, so mention relinking
    // is enabled for src-a.
    let sym_a =
        crate::parser::ingest::generation_scoped_id("probe", 1, "src/a.rs#functions:src_a_symbol");
    store
        .upsert(
            "probe",
            &sym_a,
            vec![0.0; 4],
            retired_test_payload("symbol", "auto-ingestor", json!({ "source_key": "src-a" })),
        )
        .await
        .unwrap();
    store.publish_generation("probe", "src-a", 1).await.unwrap();

    // src-b owns a symbol and a document that already mentions it.
    let sym_b =
        crate::parser::ingest::generation_scoped_id("probe", 1, "src/b.rs#functions:src_b_symbol");
    store
        .upsert(
            "probe",
            &sym_b,
            vec![0.0; 4],
            retired_test_payload("symbol", "auto-ingestor", json!({ "source_key": "src-b" })),
        )
        .await
        .unwrap();
    store.publish_generation("probe", "src-b", 1).await.unwrap();
    let mut doc_b = retired_test_payload(
        "doc_section",
        "agent",
        json!({ "source_key": "src-b", "mentions": ["src_b_symbol"] }),
    );
    doc_b.content = "see src_b_symbol".into();
    store
        .upsert("probe", "doc-b", vec![0.0; 4], doc_b)
        .await
        .unwrap();
    // upsert itself materializes the mention edge and metadata; snapshot
    // them so relink can be checked for leaving them untouched.
    let (_, before) = store.get("probe", "doc-b").await.unwrap().unwrap();
    let mentions_before = before.metadata.get("mentions").cloned();
    assert!(
        mentions_before.is_some(),
        "upsert records the src-b mention before relink"
    );

    store
        .relink_edges("probe", "src-a")
        .await
        .expect("relink on src-a");

    assert!(
        store
            .has_edge("probe", "doc-b", "RELATES_TO", &sym_b)
            .await
            .unwrap(),
        "another source's mention edge must survive src-a's relink"
    );
    let (_, doc) = store.get("probe", "doc-b").await.unwrap().unwrap();
    assert_eq!(
        doc.metadata.get("mentions").cloned(),
        mentions_before,
        "another source's mentions metadata must survive src-a's relink"
    );
}

/// #632 J-P2-1: the mention-relink gate needs an ingested *symbol* row.
/// A source-scoped ingested row at the active generation that is not a
/// symbol (a doc section, say) must not arm mention rediscovery or cleanup:
/// the gate is an index predicate, not merely "some ingestor row from this
/// source".
#[tokio::test]
async fn relink_edges_does_not_arm_mention_relinking_on_a_non_symbol_row() {
    let store = retired_test_store().await;

    // A src-a ingested row at the active generation that is not a symbol.
    let scoped = crate::parser::ingest::generation_scoped_id(
        "probe",
        1,
        "src/a.rs#doc_section:not_a_symbol",
    );
    store
        .upsert(
            "probe",
            &scoped,
            vec![0.0; 4],
            retired_test_payload(
                "doc_section",
                "auto-ingestor",
                json!({ "source_key": "src-a" }),
            ),
        )
        .await
        .unwrap();
    store.publish_generation("probe", "src-a", 1).await.unwrap();

    // A normative row, plus a stale mention-detector edge from it to a row
    // nothing rediscovers. No declaration recreates that pair, so the edge
    // surviving proves cleanup never ran rather than a replay re-creating it.
    store
        .upsert(
            "probe",
            "ghost",
            vec![0.0; 4],
            retired_test_payload("fact", "agent", json!({})),
        )
        .await
        .unwrap();
    store
        .upsert(
            "probe",
            "doc-a",
            vec![0.0; 4],
            retired_test_payload("doc_section", "agent", json!({ "source_key": "src-a" })),
        )
        .await
        .unwrap();
    store
        .with_conn(|conn| {
            conn.query(
                "MATCH (a:Memory {id: 'doc-a'}), (b:Memory {id: 'ghost'}) \
                     CREATE (a)-[:RELATES_TO {extractor: 'mention-detector'}]->(b)",
            )?;
            Ok(())
        })
        .await
        .expect("plant a stale mention-detector edge");

    store
        .relink_edges("probe", "src-a")
        .await
        .expect("relink on src-a");

    assert!(
        store
            .has_edge("probe", "doc-a", "RELATES_TO", "ghost")
            .await
            .unwrap(),
        "a non-symbol source row must not arm mention cleanup"
    );
}

/// #632 J-P3-7: ingested symbol rows are not mention-cleanup owners.
/// They are excluded from mention rediscovery (they never carry mention
/// edges), so treating them as owners would delete legacy edges nothing
/// regenerates on the first gated relink.
#[tokio::test]
async fn relink_edges_does_not_clean_mention_edges_owned_by_ingested_symbol_rows() {
    let store = retired_test_store().await;
    let sym =
        crate::parser::ingest::generation_scoped_id("probe", 1, "src/a.rs#functions:helper_symbol");
    store
        .upsert(
            "probe",
            &sym,
            vec![0.0; 4],
            retired_test_payload("symbol", "auto-ingestor", json!({ "source_key": "src-a" })),
        )
        .await
        .unwrap();
    store.publish_generation("probe", "src-a", 1).await.unwrap();
    store
        .upsert(
            "probe",
            "ghost",
            vec![0.0; 4],
            retired_test_payload("fact", "agent", json!({})),
        )
        .await
        .unwrap();
    // A declaration keeps relink doing real work, so it never takes the
    // no-work early return before the mention cleanup would run.
    store
        .upsert(
            "probe",
            "declarer",
            vec![0.0; 4],
            retired_test_payload("fact", "agent", json!({ "related_to": ["ghost"] })),
        )
        .await
        .unwrap();
    store
        .with_conn({
            let sym = sym.clone();
            move |conn| {
                conn.query(&format!(
                    "MATCH (a:Memory {{id: '{sym}'}}), (b:Memory {{id: 'ghost'}}) \
                         CREATE (a)-[:RELATES_TO {{extractor: 'mention-detector'}}]->(b)"
                ))?;
                Ok(())
            }
        })
        .await
        .expect("plant a legacy mention edge from the symbol row");

    store
        .relink_edges("probe", "src-a")
        .await
        .expect("relink on src-a");

    assert!(
        store
            .has_edge("probe", &sym, "RELATES_TO", "ghost")
            .await
            .unwrap(),
        "an ingested symbol row's mention edges are not this pass's to delete"
    );
}

/// #699 F5: the production mention pass must exclude the writing row's own
/// id under every spelling that resolves to it (full id and short alias),
/// while still linking a different symbol (#746 J-1 F5).
#[tokio::test]
async fn mention_self_edge_exclusion_covers_raw_canonical_and_bare_spellings() {
    let store = retired_test_store().await;
    let x = crate::parser::ingest::generation_scoped_id("probe", 1, "src/x.rs");
    let y = crate::parser::ingest::generation_scoped_id("probe", 1, "src/y.rs");
    for id in [&x, &y] {
        store
            .upsert(
                "probe",
                id,
                vec![0.5; 4],
                retired_test_payload("symbol", "auto-ingestor", json!({})),
            )
            .await
            .unwrap();
    }
    store
        .publish_generation("probe", PROBE_SOURCE, 1)
        .await
        .unwrap();

    // The writing row is x itself and mentions x by its logical path and by
    // its short alias, plus a different symbol y.
    let content = "self src/x.rs alias x.rs and src/y.rs";
    let mut payload = retired_test_payload("symbol", "agent", json!({ "note": "self and other" }));
    payload.content = content.to_string();
    store
        .upsert("probe", &x, vec![0.5; 4], payload)
        .await
        .unwrap();

    let (_, row) = store.get("probe", &x).await.unwrap().expect("row");
    let mentions: Vec<String> = row
        .metadata
        .get("mentions")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    assert_eq!(mentions, vec![y.clone()], "only the other symbol is kept");
    assert!(
        !store.has_edge("probe", &x, "RELATES_TO", &x).await.unwrap(),
        "no self-mention edge"
    );
    assert!(
        store.has_edge("probe", &x, "RELATES_TO", &y).await.unwrap(),
        "the other symbol is still linked"
    );
}

/// The mention symbol cache is keyed by the generation set alone, and a
/// generation counter is per namespace, so two namespaces that each
/// published generation 1 share the key {1}. The second namespace was then
/// served the first one's symbol ids, and a rule could record mentions of
/// another project's symbols.
#[tokio::test]
async fn mention_symbol_ids_are_scoped_to_their_namespace() {
    let store = retired_test_store().await;
    for namespace in ["probe", "other"] {
        let id = crate::parser::ingest::generation_scoped_id(namespace, 1, "src/lib.rs");
        store
            .upsert(
                namespace,
                &id,
                vec![0.5; 4],
                retired_test_payload("file", "auto-ingestor", json!({})),
            )
            .await
            .unwrap();
        store
            .publish_generation(namespace, PROBE_SOURCE, 1)
            .await
            .unwrap();
    }

    let first = store.mention_symbol_ids("probe").await.unwrap();
    let second = store.mention_symbol_ids("other").await.unwrap();

    assert_eq!(
        first.as_slice(),
        ["probe::1::src/lib.rs".to_string()],
        "{first:?}"
    );
    assert_eq!(
        second.as_slice(),
        ["other::1::src/lib.rs".to_string()],
        "the second namespace must see its own symbols, not the first one's: {second:?}"
    );
}
