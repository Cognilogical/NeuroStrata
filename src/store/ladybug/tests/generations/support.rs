use super::*;
use crate::store::ladybug::tests::common::{
    generation_payload, publish_fixture_generation, PROBE_SOURCE,
};
use serde_json::json;

pub(in crate::store::ladybug::tests) async fn generation_closed(
    store: &LadybugStore,
    namespace: &str,
    generation: u64,
) -> bool {
    let namespace = namespace.to_string();
    store
        .with_conn(move |conn| generation_is_closed(conn, &namespace, generation))
        .await
        .expect("generation check")
}

pub(in crate::store::ladybug::tests) fn generation_table_ddl() -> &'static str {
    "CREATE NODE TABLE IngestGeneration (id STRING, namespace STRING, source_key STRING, active_generation INT64, counter INT64, PRIMARY KEY (id))"
}

pub(in crate::store::ladybug::tests) const CRASH_CHILD_VAR: &str =
    "NEUROSTRATA_TEST_PUBLICATION_CHILD";

pub(in crate::store::ladybug::tests) const CRASH_PHASE_VAR: &str =
    "NEUROSTRATA_TEST_PUBLICATION_PHASE";

pub(in crate::store::ladybug::tests) const CRASH_GENERATION_VAR: &str =
    "NEUROSTRATA_TEST_PUBLICATION_GENERATION";

pub(in crate::store::ladybug::tests) const CRASH_MARKER_VAR: &str =
    "NEUROSTRATA_TEST_PUBLICATION_MARKER";

pub(in crate::store::ladybug::tests) const CRASH_DB_VAR: &str = "NEUROSTRATA_TEST_PUBLICATION_DB";

/// Child half of the publication crash fixture: publish generation 1,
/// stage generation 2, then enter the CAS publication with a phase barrier
/// armed. The parent kills this process at the barrier and reopens the
/// store, so the barrier is never released in-process.
pub(in crate::store::ladybug::tests) async fn publication_crash_child() {
    let db = std::env::var(CRASH_DB_VAR).expect("the child is given a database path");
    let store = LadybugStore::for_testing(&db, 4).expect("open the child store");
    store.init("crashprobe").await.expect("create the schema");

    let first = publish_fixture_generation(
        &store,
        "crashprobe",
        PROBE_SOURCE,
        &[("src/a.rs", "first generation")],
    )
    .await;
    assert_eq!(first, 1, "the fixture starts at generation 1");

    let second = store
        .begin_generation("crashprobe", PROBE_SOURCE)
        .await
        .expect("begin the staging generation");
    for (index, (path, content)) in [
        ("src/a.rs", "second generation"),
        ("src/b.rs", "second file"),
    ]
    .into_iter()
    .enumerate()
    {
        let id = crate::parser::ingest::generation_scoped_id("crashprobe", second, path);
        store
            .upsert(
                "crashprobe",
                &id,
                vec![0.0; 4],
                generation_payload(content, PROBE_SOURCE, json!({})),
            )
            .await
            .expect("stage the row");
        if index == 0 {
            publication_phase_barrier("after-first-page", second);
        }
    }
    // A staged row can be deleted while shaping a generation. A crash at
    // that point must reopen on the previous, whole generation.
    let first_id = crate::parser::ingest::generation_scoped_id("crashprobe", second, "src/a.rs");
    store
        .delete("crashprobe", &first_id)
        .await
        .expect("delete the staged row");
    publication_phase_barrier("after-delete", second);
    store
        .upsert(
            "crashprobe",
            &first_id,
            vec![0.0; 4],
            generation_payload("second generation", PROBE_SOURCE, json!({})),
        )
        .await
        .expect("restore the staged row");
    store
        .publish_generation_cas_versioned("crashprobe", PROBE_SOURCE, 1, 0, second, true)
        .await
        .expect("publish unless a barrier kills the process");
}

/// Child half of the non-CAS crash fixture: publish generation 1, stage
/// generation 2, then publish it with `publish_generation` while a phase
/// barrier is armed for generation 2.
pub(in crate::store::ladybug::tests) async fn non_cas_publication_crash_child() {
    let db = std::env::var(CRASH_DB_VAR).expect("the child is given a database path");
    let store = LadybugStore::for_testing(&db, 4).expect("open the child store");
    store.init("crashprobe").await.expect("create the schema");

    let first = publish_fixture_generation(
        &store,
        "crashprobe",
        PROBE_SOURCE,
        &[("src/a.rs", "first generation")],
    )
    .await;
    assert_eq!(first, 1, "the fixture starts at generation 1");
    publish_fixture_generation(
        &store,
        "crashprobe",
        PROBE_SOURCE,
        &[
            ("src/a.rs", "second generation"),
            ("src/b.rs", "second file"),
        ],
    )
    .await;
}
