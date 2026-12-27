use super::*;

pub(in crate::store::ladybug::tests) async fn search_with_prefilter_override(
    store: &LadybugStore,
    vector: Vec<f32>,
    limit: usize,
    prefilter_requested: bool,
) -> Result<DomainSearchOutcome> {
    search_with_prefilter_as(store, "admin", vector, limit, prefilter_requested).await
}

pub(in crate::store::ladybug::tests) async fn search_with_prefilter_as(
    store: &LadybugStore,
    principal: &str,
    vector: Vec<f32>,
    limit: usize,
    prefilter_requested: bool,
) -> Result<DomainSearchOutcome> {
    search_inner_with_prefilter(
        store,
        SearchInnerRequest {
            principal,
            namespace: "probe",
            vector,
            limit,
            include_tasks: false,
            include_archived: false,
            include_code_ast: true,
            domain_keys: HashSet::new(),
            query_text: None,
            exact: true,
            search_mode: crate::traits::SearchMode::Default,
            shown: None,
            keeps: None,
            asked_domain_keys: None,
        },
        prefilter_requested,
    )
    .await
}

/// A code row of generation 1, the active one.
pub(in crate::store::ladybug::tests) async fn seed_generation_row(
    store: &LadybugStore,
    vector: &'static str,
) {
    store
            .write_with_deadline("seeding", move |conn| {
                conn.query(&format!("CREATE (:Memory {{id: 'probe::1::src/a.rs', namespace: 'probe', content: 'needle row', user_id: 'owner', memory_type: 'code_ast', agent_name: '', location: '', location_lines: '', metadata: '{{\"source_key\": \"src\"}}', embedding: CAST({vector} AS FLOAT[4])}})"))?;
                conn.query("CREATE (:IngestGeneration {id: 'probe:src', namespace: 'probe', source_key: 'src', active_generation: 1})")?;
                Ok(())
            })
            .await
            .unwrap();
}

pub(in crate::store::ladybug::tests) fn supersede_generation(conn: &Connection) -> Result<()> {
    conn.query("MATCH (g:IngestGeneration) SET g.active_generation = 2")?;
    Ok(())
}
