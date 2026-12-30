#[cfg(test)]
use crate::store::ladybug::fault_injection;
#[cfg(test)]
use crate::store::ladybug::pause_if_armed;
use crate::store::ladybug::{
    ALIAS_MIGRATION_STATE_TABLE, EdgeProvenanceSource, KnownIds, LadybugStore, MemoryPayload,
    ONTOLOGY_MEMORY_TYPE, OntologyMetadata, RowResult, StagingMarkerState,
    TRUSTED_VAULT_IMPORT_MARKER, WriteShapeWarning, add_managed_ontology_graph_on_conn,
    alias_migration_complete, bind_unpinned_own_target, cypher_float_array,
    drop_managed_ontology_graph_on_conn, edge_provenance_entry, edge_specs,
    emit_write_shape_warning, ensure_no_dependent_managed_imports_on_conn, escape_ladybug_string,
    estimate_upsert_write_bytes, exact_target_exists, exact_target_in_namespace_exists,
    has_exact_edge_targets, inspect_memory_columns, is_trusted_vault_import,
    is_unpinned_own_target, is_valid_relation_name, legacy_alias_in_conn_for_upsert,
    legacy_row_still_present, logical_path_in_namespace, managed_projection_transition,
    materialize_stub_file_node, memory_payload_in_conn, metadata_claims_vault_provenance,
    non_quarantine_predicate, ontology_projection_options, ontology_projection_role,
    reject_embedded_namespace, reject_quarantine_namespace, resolve_target_on_write,
    retire_legacy_alias, rollback_or_report, staging_marker_state, strip_vault_provenance,
    table_exists_checked, validate_managed_payload, vector_from_value, write_shape_warnings,
    zero_vector_str,
};
use anyhow::Result;
use lbug::Connection;
use serde_json::Value;

impl LadybugStore {
    pub(super) async fn upsert_body(
        &self,
        namespace: &str,
        id: &str,
        vector: Vec<f32>,
        payload: MemoryPayload,
    ) -> Result<crate::traits::UpsertReport> {
        // Store-boundary vault provenance is enforced inside the write
        // transaction (F0553): caller-supplied stamps are stripped there
        // unless the trusted vault importer wrote them or the existing row is
        // already vault-owned, so the check and mutation share one write turn.
        //
        // A zero vector carries metadata only: it is not embedder output and
        // must not record a producer identity (#409 re-review). An empty vector
        // means the same thing as an all-zero one -- no embedder produced it --
        // so it is normalized to the store's zero vector here rather than
        // reaching the engine as a width-mismatched embedding. `append_record`
        // normalizes it identically, so both write paths agree on the input
        // (#632).
        let vector = if vector.is_empty() {
            vec![0.0; self.dimensions]
        } else {
            vector
        };
        let skip_identity = vector.iter().all(|component| *component == 0.0);
        // AC3: canonicalize resolvable targets at write time via KnownIds::resolve.
        // Fetch known symbol ids for this namespace and rewrite unqualified edge
        // targets in payload.metadata to their qualified (resolved) form when
        // unambiguous. Qualified targets are left untouched.
        // DR-1/DR-2 before any store access: a malformed address is refused
        // here even when a caller bypassed the server or task surface.
        // A qualified id names its owner. A foreign prefix is never a legacy
        // shape and must not be laundered by an existing row: without this,
        // upsert could mutate another namespace's row through this one.
        crate::domain::validate_id_for_namespace(id, namespace)?;
        // Re-spell an owned prefix with the exact stored namespace before the
        // id is used for the lexical doc, mentions, edges or the report. A
        // differently-cased prefix is the same owner; the stored spelling is
        // the one the row (and every future lookup) must carry.
        let canonical_id = crate::domain::canonicalize_id_for_namespace(id, namespace)?;
        let strict: Result<(), crate::domain::ValidationError> = (|| {
            crate::domain::validate_namespace(namespace)?;
            crate::domain::validate_id(&canonical_id)?;
            Ok(())
        })();
        let legacy_refusal: Option<crate::domain::ValidationError> = match strict {
            Ok(()) => None,
            Err(reason) => {
                // Legacy rows written before DR-1/DR-2 remain updatable
                // (feedback, edits) only when the address has a legacy-valid
                // shape. Whether the row actually exists is re-checked inside
                // the write turn, not from a preflight read that can go stale.
                if crate::domain::validate_namespace_legacy(namespace).is_err()
                    || crate::domain::validate_id_for_read(&canonical_id).is_err()
                {
                    return Err(reason.into());
                }
                Some(reason)
            }
        };
        let legacy_address = legacy_refusal.is_some();
        let namespace = namespace.to_string();
        // R14: reject empty/whitespace namespaces before hitting the store.
        if namespace.trim().is_empty() {
            anyhow::bail!("namespace must be non-empty");
        }
        // `#408`: the quarantine namespace is reserved for rows the store
        // moved out of tenant scope. Ordinary writes must never be able to
        // place a row there (#7).
        reject_quarantine_namespace(&namespace, "an upsert")?;
        reject_embedded_namespace(&namespace, "an upsert")?;
        // First-write race guard: on a pristine store, refuse the first
        // write if the configured model changed since this process
        // recorded the store's descriptor (a setup pick landed while the
        // store is open). Checked before any engine write, so a refused
        // upsert lands nothing.
        self.guard_first_write()?;
        let raw_id = id.to_string();
        let id_was_canonicalized = raw_id != canonical_id;
        // `#408`: a qualified id from a re-ingest must land on the row an older
        // binary wrote as a bare id, not create a second row. Resolved before
        // the lexical doc, mentions, edges and the report so the whole write
        // path sees the legacy row's stored identity; the write turn re-resolves
        // because a publication can repoint the alias after this read.
        //
        // Resolved before the `preserves_real_vector` probe below: that probe
        // reads through `get_row`, which swallows a failed alias load as a read
        // miss, so a transient alias-load failure must fail closed here first
        // instead of being consumed by the probe.
        let requested_id = canonical_id.clone();
        let id = match self.resolve_legacy_alias(&namespace, &requested_id).await? {
            Some(stored_id) if stored_id != requested_id => {
                tracing::debug!(
                    "store-open migration resolved memory id '{}' to legacy row '{}'",
                    requested_id,
                    stored_id
                );
                stored_id
            }
            _ => requested_id.clone(),
        };
        // A metadata-only upsert preserves whatever embedding the target row
        // already holds, so when that row is vector-bearing this write still
        // touches an embedding space: the identity gates must run for it. The
        // decision is re-made inside the write turn below (the row can change
        // between this preflight and the write); this handle is what the turn
        // consults.
        let identity_gate = self.identity_gate();
        // The first-data flip handle: built here, after the alias probe, so the
        // store-state snapshot it carries is the one those reads established
        // (not an entry-time snapshot taken before them). One clone moves into
        // the write closure below, so the task that commits the first real
        // vector write records the transition itself. Metadata-only zero
        // vectors are not embedder output: they must not flip the sidecar to
        // data-bearing before real vectors land (#523).
        let first_write_flip = self.first_write_flip(skip_identity);
        // #409: the marker write shares that writer turn: it lands before
        // the first vector MERGE, and a failure refuses the upsert with zero
        // vectors written.
        let first_write_marker = self.first_write_marker(skip_identity);

        // Every successful upsert is one sample of the MemoryCount series for
        // the namespace; anomalies surface through the rolling detector. The
        // sample is taken only after the write lands, so a refused legacy
        // address is never counted as data.
        // Deterministic race window (`#6`): a `begin_generation` that lands
        // after the alias lookup above but before the write turn is what the
        // `requested_id` reset inside the turn exists to survive. Tests arm
        // this hook to pause exactly there; production builds compile it out.
        #[cfg(test)]
        pause_if_armed(&namespace);
        // Parse shape warnings from the ORIGINAL payload before the write.
        let mut payload = payload;
        // AC3: canonicalize resolvable (unqualified) edge targets at write time,
        // and look up the node an own-namespace `ns::path` target means now.
        let mut cached_symbol_ids: Option<std::sync::Arc<Vec<String>>> = None;
        let has_unqualified_edge_target = [
            "related_to",
            "contained_by",
            "governs",
            "extracted_from",
            "depends_on",
        ]
        .iter()
        .any(|key| {
            payload
                .metadata
                .get(*key)
                .and_then(|v| v.as_array())
                .is_some_and(|arr| {
                    arr.iter().any(|item| {
                        item.as_str().is_some_and(|s| {
                            !s.contains(crate::parser::ingest::NAMESPACE_SEPARATOR)
                                || is_unpinned_own_target(&namespace, s)
                        })
                    })
                })
        });
        // Declared targets can be guaranteed exact by the caller (vault notes
        // name other notes by id, not by a path that might resolve to a symbol
        // from a different source). Path rewriting in that case would silently
        // relink the declaration to a different node (PR #363).
        let exact_edge_targets = has_exact_edge_targets(&payload.metadata);
        // Which node each stored `ns::path` target resolved to in this write.
        // Materialisation binds that node: the stored spelling alone would
        // reach a pre-generation row with the same id first, and only the
        // newest generation when another worktree's tree held the file.
        let mut rewritten_targets: std::collections::HashMap<String, String> =
            std::collections::HashMap::new();
        if has_unqualified_edge_target && !exact_edge_targets {
            let ids = self.mention_symbol_ids(&namespace).await?;
            let known = KnownIds::new(ids.iter().map(|s| s.as_str()));
            for key in [
                "related_to",
                "contained_by",
                "governs",
                "extracted_from",
                "depends_on",
            ] {
                if let Some(arr) = payload
                    .metadata
                    .get(key)
                    .and_then(|v| v.as_array())
                    .cloned()
                {
                    let mut new_arr = Vec::with_capacity(arr.len());
                    for item in arr {
                        if let Some(s) = item.as_str() {
                            if !s.contains(crate::parser::ingest::NAMESPACE_SEPARATOR) {
                                if let Some(resolved) = known.resolve(s) {
                                    // Never pin a rule to one ingest generation:
                                    // `ns::G::path` is stored as `ns::path`, which
                                    // every later generation and worktree resolves.
                                    let stored =
                                        match crate::parser::ingest::unpinned_target(&resolved) {
                                            Some(stored) => {
                                                rewritten_targets.insert(stored.clone(), resolved);
                                                stored
                                            }
                                            None => resolved,
                                        };
                                    new_arr.push(serde_json::Value::String(stored));
                                    continue;
                                }
                            } else if is_unpinned_own_target(&namespace, s) {
                                // Already stored as `ns::path` (a re-save): the
                                // same lookup finds the node it means now.
                                if let Some(resolved) = known.resolve(s) {
                                    if resolved != s {
                                        rewritten_targets.insert(s.to_string(), resolved);
                                    }
                                }
                            }
                        }
                        new_arr.push(item);
                    }
                    if let Some(obj) = payload.metadata.as_object_mut() {
                        obj.insert(key.to_string(), serde_json::Value::Array(new_arr));
                    }
                }
            }
            cached_symbol_ids = Some(ids);
        }
        // Capture raw topology before canonicalization (F17 preserve raw).
        let raw_topology_original: Option<serde_json::Value> = payload
            .metadata
            .get("topology")
            .and_then(|t| t.as_object())
            .map(|obj| {
                let mut m = serde_json::Map::new();
                for key in ["component", "target_system"] {
                    if let Some(v) = obj.get(key) {
                        m.insert(key.to_string(), v.clone());
                    }
                }
                serde_json::Value::Object(m)
            });
        let had_topology_original = payload.metadata.get("topology_original").is_some();
        // Refresh ontology before canonicalization (per-namespace).
        self.refresh_ontology(&namespace).await;
        let ontology = self.get_ontology(&namespace);
        if let Some(topology) = payload.metadata.get_mut("topology") {
            crate::rdf::canonicalize_topology(topology, &ontology);
        }
        // Stamp topology_original if changed and not already present.
        if !had_topology_original {
            if let (Some(raw), Some(topo)) =
                (&raw_topology_original, payload.metadata.get("topology"))
            {
                // Determine if any field changed.
                let mut changed = false;
                if let (Some(raw_obj), Some(topo_obj)) = (raw.as_object(), topo.as_object()) {
                    for key in ["component", "target_system"] {
                        if let (Some(Value::String(r)), Some(Value::String(c))) =
                            (raw_obj.get(key), topo_obj.get(key))
                        {
                            if r != c {
                                changed = true;
                            }
                        }
                    }
                }
                if changed {
                    if let Some(obj) = payload.metadata.as_object_mut() {
                        obj.insert("topology_original".to_string(), raw.clone());
                    }
                }
            }
        }
        if payload.metadata.is_object() {
            let now_ts = chrono::Utc::now().timestamp();
            crate::domain::materialize_facets_bitemporal(
                &payload.memory_type,
                &mut payload.metadata,
                now_ts,
            );
        }

        // Write-side concept_iri stamping (F20): if metadata.concept_iri absent
        // and metadata.domain resolves to v2 registry entry with concept_iri,
        // stamp metadata.concept_iri (string or string[] for multi-domain).
        if payload.metadata.get("concept_iri").is_none() {
            if let Some(domain_val) = payload.metadata.get("domain").cloned() {
                let domains: Vec<String> = match &domain_val {
                    serde_json::Value::String(s) => vec![s.clone()],
                    serde_json::Value::Array(arr) => arr
                        .iter()
                        .filter_map(|v| v.as_str().map(|s| s.to_string()))
                        .collect(),
                    _ => vec![],
                };
                // normalize slugs
                let mut slugs: Vec<String> = domains
                    .iter()
                    .filter_map(|d| crate::domain::normalize_domain_slug(d))
                    .collect();
                slugs.sort();
                slugs.dedup();
                if !slugs.is_empty() {
                    // read the stored registry row, wherever it lives (optional)
                    let reg_payload_opt = match self.stored_registry_row(&namespace).await {
                        Ok(p) => p,
                        Err(e) => {
                            tracing::warn!("registry lookup failed for '{namespace}': {e}");
                            None
                        }
                    };
                    let mut iris: Vec<String> = Vec::new();
                    if let Some((_, reg_payload)) = &reg_payload_opt {
                        let entries =
                            crate::registry::registry_domain_entries(&reg_payload.metadata);
                        for slug in &slugs {
                            for e in &entries {
                                if e.get("slug").and_then(|s| s.as_str()) == Some(slug.as_str()) {
                                    if let Some(iri) = e.get("concept_iri").and_then(|v| v.as_str())
                                    {
                                        if !iri.trim().is_empty()
                                            && !iris.contains(&iri.to_string())
                                        {
                                            iris.push(iri.to_string());
                                        }
                                    }
                                }
                            }
                        }
                    }

                    // Ontology grounding (F21): if registry did not provide iris, consult vocabulary.
                    let mut strict_missing = false;
                    if iris.is_empty() {
                        let reg_meta = reg_payload_opt
                            .as_ref()
                            .map(|(_, p)| p.metadata.clone())
                            .unwrap_or(serde_json::Value::Null);
                        if let Some(cfg) = crate::ontology_grounding::resolve_config(&reg_meta) {
                            match crate::ontology_grounding::load_vocabulary(&cfg.path) {
                                Ok(vocab) => {
                                    let v_iris =
                                        crate::ontology_grounding::concept_iris_from_vocabulary(
                                            &vocab, &slugs,
                                        );
                                    if v_iris.is_empty() {
                                        if cfg.mode == "strict" {
                                            strict_missing = true;
                                        }
                                    } else {
                                        iris = v_iris;
                                    }
                                }
                                Err(_) => {
                                    // warnings handled by ontology_warnings surface
                                }
                            }
                        }
                    }

                    if !iris.is_empty() {
                        let val = if iris.len() == 1 {
                            serde_json::json!(iris[0])
                        } else {
                            let mut s = iris.clone();
                            s.sort();
                            s.dedup();
                            serde_json::json!(s)
                        };
                        if let Some(obj) = payload.metadata.as_object_mut() {
                            obj.insert("concept_iri".to_string(), val);
                        }
                    }

                    if strict_missing {
                        if let Some(obj) = payload.metadata.as_object_mut() {
                            obj.insert(
                                "validation_warning".to_string(),
                                serde_json::json!(format!(
                                    "ontology: no concept_iri for domain(s) {}",
                                    slugs.join(", ")
                                )),
                            );
                        }
                    }
                }
            }
        }
        // Mention detection (OxiRS §1.8): only for agent/user-written rows.
        let mut mentions_for_write: Vec<String> = Vec::new();
        if payload.user_id != "auto-ingestor" {
            let ids = match cached_symbol_ids {
                Some(ids) => ids,
                None => self.mention_symbol_ids(&namespace).await?,
            };
            let known = KnownIds::new(ids.iter().map(|s| s.as_str()));
            let mut mentions =
                crate::mention::detect_mentions(&payload.content, &payload.location, &known);
            // Exclude both spellings: a noncanonical row updated in place keeps
            // its raw id, and a self-mention under either address must not
            // create an edge to itself.
            mentions.retain(|m| m != &id && m != &raw_id && m != &canonical_id);
            // Skip symbols already declared via related_to (declared intent wins).
            if let Some(arr) = payload
                .metadata
                .get("related_to")
                .and_then(|v| v.as_array())
            {
                let declared: std::collections::HashSet<String> = arr
                    .iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect();
                mentions.retain(|m| !declared.contains(m));
            }
            if !mentions.is_empty() {
                if let Some(obj) = payload.metadata.as_object_mut() {
                    obj.insert("mentions".to_string(), serde_json::json!(mentions));
                }
            } else {
                if let Some(obj) = payload.metadata.as_object_mut() {
                    obj.remove("mentions");
                }
            }
            mentions_for_write = mentions;
        }

        let mut shape_warnings = write_shape_warnings(&payload);
        // SHACL validation of the payload against the namespace's compiled
        // shapes, purely advisory: violations surface as warnings, never a
        // failed write.
        let shacl_adapter = crate::rdf::reasoning::ReasoningAdapter::new();
        if let Some(ont_idx) = self.ontology.load().get(namespace.as_str()) {
            // SHACL violations land in the warning list instead of being
            // discarded: every finding surfaces to the writer, never blocks.
            for v in shacl_adapter.validate_payload(ont_idx, &payload) {
                shape_warnings.push(WriteShapeWarning {
                    field: v.field,
                    why: v.why,
                    skipped: "SHACL (advisory)".to_string(),
                });
            }
        }
        for v in crate::rdf::validate_memory(&payload) {
            shape_warnings.push(WriteShapeWarning {
                field: v.field,
                why: v.why,
                skipped: "SHACL Core (warn-first)".to_string(),
            });
        }
        // The stub materializer needs the embedding width for its zero vector;
        // captured here so the closure stays `FnOnce + Send + 'static`.
        let dimensions = self.dimensions;
        // #414/#453: estimate AFTER canonicalization/enrichment so the facets,
        // mentions, declared edges and stub nodes actually written are all
        // counted. The authoritative cap check runs inside the writer turn.
        let incoming_bytes = estimate_upsert_write_bytes(
            vector.len(),
            &id,
            &namespace,
            &payload,
            dimensions,
            &mentions_for_write,
        );
        // No pre-flight here: capacity can be freed between a measurement and
        // the writer turn. The authoritative check inside the turn decides.
        let zero_vec = zero_vector_str(dimensions);
        // Keep a payload copy: the lexical id must be the one the write turn
        // actually chose, which can differ from the id resolved before it.
        let lexical_payload = payload.clone();
        let refresh_ont_after_upsert = payload.memory_type == "action_type"
            || crate::registry::is_registry_row(&payload.metadata);
        let registry_id = crate::registry::registry_row_id(&namespace);
        let ns_for_post_refresh = namespace.clone();
        // `#11`: a request whose stripped logical path still begins with
        // `"{namespace}::"` may resolve through the prefixed-bare fallback,
        // which records an alias inside the write turn. Invalidate the cached
        // alias map afterwards so reads see the new bridge immediately.
        let prefixed_request_alias = {
            let logical = logical_path_in_namespace(&requested_id, &namespace);
            logical.starts_with(&format!(
                "{namespace}{}",
                crate::parser::ingest::NAMESPACE_SEPARATOR
            ))
        };
        // Set only when the writer turn retired a stale alias; the in-memory
        // alias cache must be dropped before its next lookup.
        let retired_alias = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let retired_alias_in_turn = retired_alias.clone();
        // Snapshot provenance before the write turn so the unverified-open
        // guard below never observes a later state change.
        let open_verified = self.open_provenance.is_verified();
        // Managed ontology/registry payloads are parsed and bounded before the
        // write turn: a malformed document is refused before anything is
        // locked or mutated (spec §8.2).
        validate_managed_payload(&namespace, &id, &payload)?;
        // Catalog handle for the managed-projection sync inside the row tx.
        let catalog_context = self.ontobug_catalog_on_conn();
        let payload_for_write = payload;
        let outcome = self.write_with_deadline_within_cap("writing a memory", Some(incoming_bytes), move |conn| {
            let mut payload = payload_for_write.clone();
            // F0547/F0548/F0553: vault provenance decision inside the write
            // transaction so a concurrent write cannot race the check. Trust
            // only internal import marker (not spoofable agent_name, not
            // mutable existing-row vault_source metadata).
            if is_trusted_vault_import(&payload.metadata) {
                if let Some(obj) = payload.metadata.as_object_mut() {
                    obj.remove(TRUSTED_VAULT_IMPORT_MARKER);
                }
            } else if metadata_claims_vault_provenance(&payload.metadata) {
                strip_vault_provenance(&mut payload.metadata);
            } else if let Some(obj) = payload.metadata.as_object_mut() {
                obj.remove(TRUSTED_VAULT_IMPORT_MARKER);
            }
            // `#8`/`#15`: an unverified recovery open must fail closed before
            // touching `Memory` when a qualified write would depend on migration
            // state it cannot verify — an interrupted alias ledger, or a legacy
            // store whose aliases or namespaces have not been migrated yet.
            // Snapshotting `open_verified` before the turn keeps this decision
            // stable while the closure runs.
            if !open_verified && table_exists_checked(conn, "Memory")? {
                let ledger_incomplete = table_exists_checked(conn, ALIAS_MIGRATION_STATE_TABLE)?
                    && !alias_migration_complete(conn)?;
                let alias_table_exists = table_exists_checked(conn, "LegacyIdAlias")?;
                let columns = inspect_memory_columns(conn)?;
                let has_null_namespace = !columns.iter().any(|column| column.name == "namespace")
                    || conn
                        .query("MATCH (m:Memory) WHERE m.namespace IS NULL RETURN m.id LIMIT 1")?
                        .next()
                        .is_some();
                let is_qualified_req =
                    crate::parser::ingest::is_qualified(&namespace, &requested_id)
                        || crate::parser::generation::split_scoped_id(&requested_id).is_some();
                if ledger_incomplete
                    || (is_qualified_req && (has_null_namespace || !alias_table_exists))
                {
                    anyhow::bail!(
                        "unverified recovery open cannot perform qualified writes while legacy store migration is pending or incomplete"
                    );
                }
            }
            // Composite Rec #14: memory ids are globally unique (PRIMARY KEY), so
            // an upsert of an existing id into a DIFFERENT namespace would silently
            // relocate the row. The owner check runs inside the write turn, once,
            // so the preflight read cannot go stale before the write lands.
            let owner_of = |conn: &Connection, candidate: &str| -> Result<Option<String>> {
                let query = format!(
                    "MATCH (m:Memory {{id: '{}'}}) RETURN m.namespace LIMIT 1",
                    escape_ladybug_string(candidate)
                );
                let mut result = conn.query(&query)?;
                Ok(result.next().map(|row| row.row_result()).transpose()?.map(|row| format!("{}", row[0])))
            };
            // Test-only: model a `begin_generation` that lands after the
            // pre-turn alias resolution but before this writer turn, so the
            // inner staging check has to re-decide freshness itself.
            #[cfg(test)]
            if fault_injected!(StagingMarkerAfterAliasMatch) {
                if let Some((scoped_namespace, generation, _)) =
                    crate::parser::generation::split_scoped_id(&requested_id)
                {
                    if scoped_namespace == namespace {
                        conn.query(&format!(
                            "MERGE (s:StagingGeneration {{id: '{}::race'}}) SET s.namespace = '{}', s.source_key = 'race', s.generation = {generation}, s.base_generation = 0, s.created_at = {}",
                            escape_ladybug_string(&crate::parser::ingest::generation_key(
                                &namespace, "race"
                            )),
                            escape_ladybug_string(&namespace),
                            chrono::Utc::now().timestamp()
                        ))?;
                    }
                }
            }
            // Ownership and the in-place decision read the caller's canonical
            // identity and its raw spelling — never the alias resolved before
            // this turn, which a publication may have repointed since.
            let raw_owner = if id_was_canonicalized {
                owner_of(conn, &raw_id)?
            } else {
                None
            };
            let canonical_owner = owner_of(conn, &canonical_id)?;
            for (candidate, owner) in [(&raw_id, &raw_owner), (&canonical_id, &canonical_owner)] {
                if let Some(existing_ns) = owner {
                    if existing_ns != &namespace {
                        anyhow::bail!(
                            "cross-namespace id collision: memory '{}' belongs to namespace '{}', cannot upsert into '{}'",
                            candidate,
                            existing_ns,
                            namespace
                        );
                    }
                }
            }
            // A differently-spelled row that already lives in this namespace is
            // updated in place: forking a second row under the new spelling
            // would split one memory in two. Only the raw spelling can own that
            // in-place update; an existing canonical row means the canonical
            // write is the authoritative one.
            let update_in_place =
                id_was_canonicalized && raw_owner.is_some() && canonical_owner.is_none();
            // Finalize the id this turn writes, in one place and one explicit
            // precedence order: an in-place legacy spelling wins; otherwise a
            // live staging marker pins the generation-scoped id; otherwise the
            // alias as recorded now decides between the legacy row and a new
            // write. An expired marker is not an in-flight generation: writing
            // through its alias would mutate the live row.
            let mut used_alias = false;
            let mut write_id = if update_in_place {
                raw_id.clone()
            } else {
                canonical_id.clone()
            };
            if !update_in_place {
                if let Some((scoped_namespace, generation, _)) =
                    crate::parser::generation::split_scoped_id(&requested_id)
                {
                    if scoped_namespace == namespace {
                        match staging_marker_state(conn, &namespace, generation)? {
                            StagingMarkerState::Expired => anyhow::bail!(
                                "generation {} of namespace '{}' has an expired staging marker; refusing to write",
                                generation,
                                namespace
                            ),
                            // A marker can appear after the async lookup above.
                            // The staged row must keep the requested scoped id
                            // or `abort_generation` cannot discard the write.
                            StagingMarkerState::Fresh => {
                                write_id = requested_id.clone();
                            }
                            // No marker: an older binary may have written a
                            // generation-scoped id directly. Re-read the alias
                            // inside this turn; the lookup refuses closed
                            // generations, so an aborted or superseded id
                            // keeps its own identity instead of mutating the
                            // live bare row.
                            StagingMarkerState::Absent => {
                                if let Some(stored) = legacy_alias_in_conn_for_upsert(
                                    conn,
                                    &namespace,
                                    &requested_id,
                                )? {
                                    write_id = stored;
                                    used_alias = true;
                                }
                            }
                        }
                    } else if let Some(stored) =
                        legacy_alias_in_conn_for_upsert(conn, &namespace, &requested_id)?
                    {
                        write_id = stored;
                        used_alias = true;
                    }
                } else if let Some(stored) =
                    legacy_alias_in_conn_for_upsert(conn, &namespace, &requested_id)?
                {
                    write_id = stored;
                    used_alias = true;
                }
            }
            // One authoritative ownership read for the id that will actually be
            // written. An alias that names a row in another namespace must not
            // redirect this write, and a stale alias whose target is gone must
            // not resurrect it.
            let mut write_owner = owner_of(conn, &write_id)?;
            if used_alias && write_owner.is_none() {
                // The legacy row the alias named was deleted after the mapping
                // was recorded. Ignore and retire the stale alias so a
                // qualified re-ingest creates the canonical row instead of
                // recreating a deleted bare identity.
                retire_legacy_alias(conn, &namespace, &requested_id)?;
                retired_alias_in_turn.store(true, std::sync::atomic::Ordering::Release);
                write_id = canonical_id.clone();
                write_owner = owner_of(conn, &write_id)?;
            }
            if let Some(existing_ns) = &write_owner {
                if existing_ns != &namespace {
                    anyhow::bail!(
                        "cross-namespace id collision: memory '{}' belongs to namespace '{}', cannot upsert into '{}'",
                        write_id,
                        existing_ns,
                        namespace
                    );
                }
            }
            let row_exists = write_owner.is_some();
            let id = write_id;
            // The final id decides managed validation: alias/staging/legacy
            // precedence can rewrite the caller's spelling, so the pre-turn
            // fail-fast check is repeated against the id this turn stores.
            validate_managed_payload(&namespace, &id, &payload)?;
            // Legacy-shaped rows remain updatable only when they already
            // exist: the recheck lives in this turn so a row deleted after the
            // preflight read is not recreated by the write.
            if legacy_address && !legacy_row_still_present(conn, &namespace, &id)? {
                return Err(match &legacy_refusal {
                    Some(reason) => reason.clone().into(),
                    None => anyhow::anyhow!(
                        "legacy-shaped memory '{}' is not present in namespace '{}'; refusing to create it",
                        id,
                        namespace
                    ),
                });
            }
            // Managed-source writes need the catalog tables. DDL runs before
            // the row transaction (spec §7.1): `CALL table_info` ends an
            // explicit transaction. The pre- and post-images decide whether
            // the tables must exist; without them no managed projection can
            // exist to drop either, so an ordinary write pays no catalog probe.
            let pre_image = memory_payload_in_conn(conn, &namespace, &id)?;
            let pre_managed = pre_image.as_ref().is_some_and(|pre| {
                pre.memory_type == ONTOLOGY_MEMORY_TYPE
                    || crate::registry::is_registry_row_payload(&id, &namespace, pre)
            });
            let post_managed = payload.memory_type == ONTOLOGY_MEMORY_TYPE
                || crate::registry::is_registry_row_payload(&id, &namespace, &payload);
            let catalog_tables = if pre_managed || post_managed {
                let catalog = ontobug::Catalog::from_database_uninitialized(
                    std::sync::Arc::clone(&catalog_context.db),
                    &catalog_context.local_path,
                );
                catalog
                    .ensure_table_on(conn)
                    .map_err(|error| anyhow::anyhow!(error))?;
                true
            } else {
                false
            };
            let safe_id = escape_ladybug_string(&id);
            let safe_ns = escape_ladybug_string(&namespace);
            let safe_content = escape_ladybug_string(&payload.content);
            let safe_user_id = escape_ladybug_string(&payload.user_id);
            let safe_memory_type = escape_ladybug_string(&payload.memory_type);
            let safe_agent_name = escape_ladybug_string(
                payload.agent_name.as_deref().unwrap_or("unknown"),
            );
            let safe_location = escape_ladybug_string(&payload.location);
            let safe_location_lines = escape_ladybug_string(&payload.location_lines);
            let safe_metadata = escape_ladybug_string(&serde_json::to_string(&payload.metadata)?);

            let vec_str = cypher_float_array(&vector);

            // Re-decide the metadata-only case inside the turn: the row may
            // have become vector-bearing after the preflight probe, and this
            // write would then preserve a real embedding without running the
            // identity gates (#632).
            let preserves_real_vector = if skip_identity && row_exists {
                let probe = format!(
                    "MATCH (m:Memory {{id: '{}', namespace: '{}'}}) RETURN m.embedding LIMIT 1",
                    safe_id, safe_ns
                );
                match conn.query(&probe)?.next().map(|row| row.row_result()).transpose()? {
                    Some(row) => row
                        .first()
                        .map(vector_from_value)
                        .transpose()?
                        .is_some_and(|vector| vector.iter().any(|value| *value != 0.0)),
                    None => false,
                }
            } else {
                false
            };
            // #409: the marker and the row/vector write are one unit. Wrapping
            // them in a transaction means a write failure cannot leave a marker
            // behind in a store that holds no vector from this write.
            conn.query("BEGIN TRANSACTION")?;
            let write = (|| -> Result<()> {
                if !skip_identity || preserves_real_vector {
                    // The same entry point refuses a write under a serving
                    // descriptor different from a data-bearing store's
                    // recorded one, and refuses a persisted marker that
                    // disagrees with it or with the sidecar.
                    identity_gate.check(conn, false)?;
                }
                first_write_marker
                    .ensure_written_before_first_vector(conn, preserves_real_vector)?;
                if row_exists {
                    // Update only the row this namespace owns. A foreign row with
                    // the same id was refused above and is never touched.
                    // A metadata-only zero vector must not erase a stored real
                    // embedding on an existing row: preserve the vector (#523).
                    let update_query = if skip_identity {
                        format!(
                            "MATCH (m:Memory {{id: '{}', namespace: '{}'}}) SET m.content = '{}', m.user_id = '{}', m.memory_type = '{}', m.agent_name = '{}', m.location = '{}', m.location_lines = '{}', m.metadata = '{}'",
                            safe_id, safe_ns, safe_content, safe_user_id, safe_memory_type, safe_agent_name, safe_location, safe_location_lines, safe_metadata
                        )
                    } else {
                        format!(
                            "MATCH (m:Memory {{id: '{}', namespace: '{}'}}) SET m.content = '{}', m.user_id = '{}', m.memory_type = '{}', m.agent_name = '{}', m.location = '{}', m.location_lines = '{}', m.metadata = '{}', m.embedding = {}",
                            safe_id, safe_ns, safe_content, safe_user_id, safe_memory_type, safe_agent_name, safe_location, safe_location_lines, safe_metadata, vec_str
                        )
                    };
                    conn.query(&update_query)?;
                } else {
                    // Strict new write: no row exists for this id anywhere, so a
                    // plain CREATE lands exactly one row in the requested namespace.
                    let insert_query = format!(
                        "CREATE (m:Memory {{id: '{}', namespace: '{}', content: '{}', user_id: '{}', memory_type: '{}', agent_name: '{}', location: '{}', location_lines: '{}', metadata: '{}', embedding: {}}})",
                        safe_id, safe_ns, safe_content, safe_user_id, safe_memory_type, safe_agent_name, safe_location, safe_location_lines, safe_metadata, vec_str
                    );
                    conn.query(&insert_query)?;
                }
                // Project the managed ontology/registry graphs from the
                // post-image and drop those the pre-image owned but the
                // post-image no longer does, in this same transaction: a
                // failed projection rolls the row write back with it.
                if catalog_tables {
                    let transition = managed_projection_transition(
                        &namespace,
                        &id,
                        pre_image.as_ref(),
                        &payload,
                    )?;
                    if !transition.is_empty() {
                        let scope =
                            crate::store::ontology_catalog::namespace_projection_scope(&namespace)?;
                        let extra_identities: Vec<String> = pre_image
                            .as_ref()
                            .and_then(|payload| {
                                OntologyMetadata::from_metadata(&payload.metadata).ok()
                            })
                            .and_then(|metadata| metadata.ontology_iri)
                            .into_iter()
                            .collect();
                        Self::with_ontobug_catalog_on_conn(
                            &catalog_context,
                            conn,
                            &scope,
                            |catalog, conn, scope| {
                                for graph in &transition.drops {
                                    ensure_no_dependent_managed_imports_on_conn(
                                        catalog,
                                        conn,
                                        scope,
                                        graph,
                                        &extra_identities,
                                    )?;
                                }
                                for graph in &transition.drops {
                                    drop_managed_ontology_graph_on_conn(
                                        catalog, conn, scope, graph,
                                    )?;
                                }
                                for write in &transition.writes {
                                    let (role, options) = match &write.ontology {
                                        Some(metadata) => (
                                            ontology_projection_role(metadata),
                                            ontology_projection_options(metadata),
                                        ),
                                        None => (
                                            ontobug::SchemaRole::Shacl,
                                            ontobug::AddOptions::default(),
                                        ),
                                    };
                                    add_managed_ontology_graph_on_conn(
                                        catalog,
                                        conn,
                                        scope,
                                        &write.graph,
                                        &write.document,
                                        role,
                                        &options,
                                    )?;
                                }
                                Ok(())
                            },
                        )?;
                    }
                }
                Ok(())
            })();
            match write {
                Ok(()) => {
                    if let Err(error) = conn.query("COMMIT") {
                        return Err(rollback_or_report(
                            conn,
                            anyhow::anyhow!("transaction commit failed: {error}"),
                        ));
                    }
                }
                Err(error) => {
                    return Err(rollback_or_report(conn, error));
                }
            }

            // The core row write has landed, so this write's data is in the
            // store: record the first-data transition here, in the
            // committing task, before the best-effort edge bookkeeping.
            // The caller may already have been released by the write
            // deadline; the transition must not depend on what the
            // caller observed. Monotonic and idempotent, so a
            // collision-retry re-run of this closure is safe.
            first_write_flip.flip_store_state_to_data(preserves_real_vector);

            // Emit shape warnings after successful row write.
            for w in &shape_warnings {
                emit_write_shape_warning(&namespace, &id, w);
            }

            let mut deferred_edges = Vec::new();
            let edge_now = chrono::Utc::now().timestamp();

            // F6: collect resolved edge provenance entries to stamp on the row.
            let mut resolved_edge_entries: Vec<serde_json::Value> = Vec::new();

            // Materialise the edges this memory declares. A target that does not exist
            // yet simply produces no edge: MATCH finds nothing and MERGE never runs.
            // That is deliberate -- a rule may name a file the ingester has not reached.
            for edge in edge_specs(&payload.metadata) {
                // F18 endpoint role: GOVERNS requires rule source.
                if edge.rel_type == "GOVERNS" && !(payload.memory_type == "rule" || payload.memory_type == "fact" || payload.memory_type == "context") {
                    emit_write_shape_warning(&namespace, &id, &WriteShapeWarning {
                        field: "metadata.governs".to_string(),
                        why: format!("endpoint role mismatch: GOVERNS requires source=rule (got {})", payload.memory_type),
                        skipped: "this edge materialization".to_string(),
                    });
                    continue;
                }
                let target = if exact_edge_targets {
                    // The caller guaranteed exact ids, so do not infer a path
                    // or a generation: materialising must bind what it named
                    // even when another node shares the logical path (#363).
                    // The verbatim id is a real note id too (`<ns>::7::path`
                    // is exported as-is), so it is tried before the namespace
                    // prefix is read as an alias for a bare id.
                    match crate::parser::ingest::exact_target_match_fallible(
                        &namespace,
                        &edge.target_id,
                        |candidate| {
                            exact_target_in_namespace_exists(conn, &namespace, candidate)
                                .map_err(|e| e.to_string())
                        },
                    ) {
                        Ok(Some(found)) => found.to_string(),
                        Ok(None) => {
                            deferred_edges.push(crate::traits::EdgeResolutionStatus {
                                rel_type: edge.rel_type.to_string(),
                                declared_target: edge.target_id.clone(),
                                declaration_index: edge.declaration_index,
                                resolution: crate::traits::TargetResolution::Missing,
                            });
                            emit_write_shape_warning(&namespace, &id, &WriteShapeWarning {
                                field: format!("metadata.{}", edge.rel_type.to_lowercase()),
                                why: "exact target does not exist yet".to_string(),
                                skipped: "this edge materialization".to_string(),
                            });
                            continue;
                        }
                        Err(e) => {
                            deferred_edges.push(crate::traits::EdgeResolutionStatus {
                                rel_type: edge.rel_type.to_string(),
                                declared_target: edge.target_id.clone(),
                                declaration_index: edge.declaration_index,
                                resolution: crate::traits::TargetResolution::Failed(e),
                            });
                            emit_write_shape_warning(&namespace, &id, &WriteShapeWarning {
                                field: format!("metadata.{}", edge.rel_type.to_lowercase()),
                                why: "exact target lookup failed".to_string(),
                                skipped: "this edge materialization".to_string(),
                            });
                            continue;
                        }
                    }
                } else if let Some(found) =
                    bind_unpinned_own_target(conn, &namespace, &edge.target_id, &rewritten_targets)
                {
                    found
                } else if edge.target_id.contains(crate::parser::ingest::NAMESPACE_SEPARATOR) {
                    // (E) Qualified: exact ID lookup in any namespace.
                    match exact_target_exists(conn, &edge.target_id) {
                        Ok(true) => edge.target_id.clone(),
                        Ok(false) => {
                            if let Some(stripped) = edge.target_id.strip_prefix(&format!("{}{}", namespace, crate::parser::ingest::NAMESPACE_SEPARATOR)) {
                                match resolve_target_on_write(conn, &namespace, stripped) {
                                    crate::traits::TargetResolution::Resolved(found) => found,
                                    _ => {
                                        deferred_edges.push(crate::traits::EdgeResolutionStatus {
                                            rel_type: edge.rel_type.to_string(),
                                            declared_target: edge.target_id.clone(),
                                            declaration_index: edge.declaration_index,
                                            resolution: crate::traits::TargetResolution::Missing,
                                        });
                                        emit_write_shape_warning(&namespace, &id, &WriteShapeWarning {
                                            field: format!("metadata.{}", edge.rel_type.to_lowercase()),
                                            why: "qualified target does not exist".to_string(),
                                            skipped: "this edge materialization".to_string(),
                                        });
                                        continue;
                                    }
                                }
                            } else {
                                deferred_edges.push(crate::traits::EdgeResolutionStatus {
                                    rel_type: edge.rel_type.to_string(),
                                    declared_target: edge.target_id.clone(),
                                    declaration_index: edge.declaration_index,
                                    resolution: crate::traits::TargetResolution::Missing,
                                });
                                emit_write_shape_warning(&namespace, &id, &WriteShapeWarning {
                                    field: format!("metadata.{}", edge.rel_type.to_lowercase()),
                                    why: "qualified target does not exist".to_string(),
                                    skipped: "this edge materialization".to_string(),
                                });
                                continue;
                            }
                        }
                        Err(e) => {
                            deferred_edges.push(crate::traits::EdgeResolutionStatus {
                                rel_type: edge.rel_type.to_string(),
                                declared_target: edge.target_id.clone(),
                                declaration_index: edge.declaration_index,
                                resolution: crate::traits::TargetResolution::Failed(e.to_string()),
                            });
                            emit_write_shape_warning(&namespace, &id, &WriteShapeWarning {
                                field: format!("metadata.{}", edge.rel_type.to_lowercase()),
                                why: "target lookup failed".to_string(),
                                skipped: "this edge materialization".to_string(),
                            });
                            continue;
                        }
                    }
                } else {
                    match resolve_target_on_write(conn, &namespace, &edge.target_id) {
                        crate::traits::TargetResolution::Resolved(found) => found,
                        // Spec §3.2: a GOVERNS target that names a file not yet
                        // ingested auto-materialises a stub `file` node so the
                        // edge forms immediately instead of waiting for an
                        // ingest that may never come. Only the unqualified,
                        // unambiguous `Missing` case stubs -- an ambiguous or
                        // failed resolution, or a qualified cross-namespace id,
                        // still defers.
                        crate::traits::TargetResolution::Missing
                            if edge.rel_type == "GOVERNS" && payload.memory_type == "rule" =>
                        {
                            match materialize_stub_file_node(
                                conn,
                                &namespace,
                                &edge.target_id,
                                &zero_vec,
                            ) {
                                Ok(stub_id) => stub_id,
                                Err(e) => {
                                    deferred_edges.push(crate::traits::EdgeResolutionStatus {
                                        rel_type: edge.rel_type.to_string(),
                                        declared_target: edge.target_id.clone(),
                                        declaration_index: edge.declaration_index,
                                        resolution: crate::traits::TargetResolution::Failed(
                                            e.to_string(),
                                        ),
                                    });
                                    emit_write_shape_warning(&namespace, &id, &WriteShapeWarning {
                                        field: format!("metadata.{}", edge.rel_type.to_lowercase()),
                                        why: "stub materialization failed".to_string(),
                                        skipped: "this edge materialization".to_string(),
                                    });
                                    continue;
                                }
                            }
                        }
                        resolution @ crate::traits::TargetResolution::Missing
                        | resolution @ crate::traits::TargetResolution::Ambiguous(_)
                        | resolution @ crate::traits::TargetResolution::Failed(_) => {
                            deferred_edges.push(crate::traits::EdgeResolutionStatus {
                                rel_type: edge.rel_type.to_string(),
                                declared_target: edge.target_id.clone(),
                                declaration_index: edge.declaration_index,
                                resolution,
                            });
                            emit_write_shape_warning(&namespace, &id, &WriteShapeWarning {
                                field: format!("metadata.{}", edge.rel_type.to_lowercase()),
                                why: "unqualified target is missing or ambiguous".to_string(),
                                skipped: "this edge materialization".to_string(),
                            });
                            continue;
                        }
                    }
                };
                // F18 endpoint role matrix: check source/target memory types.
                let target_type = {
                    let q = format!(
                        "MATCH (m:Memory {{id: '{}'}}) WHERE {} RETURN m.memory_type",
                        escape_ladybug_string(&target),
                        non_quarantine_predicate("m")
                    );
                    match conn.query(&q) {
                        // Disposition: a failed row takes this query's failure path (warn, empty type).
                        Ok(mut r) => match r.next().map(|row| row.row_result()).transpose() {
                            Ok(row) => row.map(|row| format!("{}", row[0])).unwrap_or_default(),
                            Err(e) => {
                                tracing::warn!("upsert target_type lookup failed for {target}: {e}");
                                String::new()
                            }
                        },
                        Err(e) => {
                            tracing::warn!("upsert target_type lookup failed for {target}: {e}");
                            String::new()
                        }
                    }
                };
                if !crate::rdf::shacl::endpoint_role_allowed(edge.rel_type, &payload.memory_type, &target_type) {
                    emit_write_shape_warning(&namespace, &id, &WriteShapeWarning {
                        field: format!("metadata.{}", edge.rel_type.to_lowercase()),
                        why: format!("endpoint role mismatch: {} (source={} target={})", edge.rel_type, payload.memory_type, target_type),
                        skipped: "warn-only: edge materialized despite role mismatch".to_string(),
                    });
                    // warn-only: do not skip edge materialization
                }
                // F18: GOVERNS source must be rule even when target missing/stubbed.
                // (handled above for resolved targets; missing targets skip role check)
                // F6: stamp edge provenance for this resolved declaration.
                let source = EdgeProvenanceSource::from_row(
                    &payload.metadata,
                    &payload.location,
                    &payload.location_lines,
                    &payload.content,
                );
                let (evidence_id, entry) = edge_provenance_entry(
                    &id,
                    edge.rel_type,
                    edge.declaration_index,
                    &edge.target_id,
                    &target,
                    if edge.points_at_target {
                        "self_to_target"
                    } else {
                        "target_to_self"
                    },
                    &source,
                );
                resolved_edge_entries.push(entry);
                if !is_valid_relation_name(edge.rel_type) {
                    deferred_edges.push(crate::traits::EdgeResolutionStatus {
                        rel_type: edge.rel_type.to_string(),
                        declared_target: edge.target_id.clone(),
                        declaration_index: edge.declaration_index,
                        resolution: crate::traits::TargetResolution::Failed(
                            "invalid relation name for Cypher interpolation".to_string(),
                        ),
                    });
                    continue;
                }
                let target_safe = escape_ladybug_string(&target);
                let (from, to) = if edge.points_at_target {
                    (safe_id.as_str(), target_safe.as_str())
                } else {
                    (target_safe.as_str(), safe_id.as_str())
                };
                let evidence_id_safe = escape_ladybug_string(&evidence_id);
                let edge_query = format!(
                    "MATCH (a:Memory {{id: '{}'}}), (b:Memory {{id: '{}'}}) WHERE {} AND {} MERGE (a)-[r:{}]->(b) ON CREATE SET r.source = '{}', r.valid_from = {}, r.valid_to = 0, r.generation = 0, r.extractor = 'upsert', r.confidence = 1.0, r.evidence_id = '{}', r.origin = 'local' ON MATCH SET r.source = '{}', r.valid_from = {}, r.extractor = 'upsert', r.evidence_id = '{}'",
                    from,
                    to,
                    non_quarantine_predicate("a"),
                    non_quarantine_predicate("b"),
                    edge.rel_type, safe_ns, edge_now, evidence_id_safe, safe_ns, edge_now, evidence_id_safe
                );
                if let Err(e) = conn.query(&edge_query) {
                    deferred_edges.push(crate::traits::EdgeResolutionStatus {
                        rel_type: edge.rel_type.to_string(),
                        declared_target: edge.target_id.clone(),
                        declaration_index: edge.declaration_index,
                        resolution: crate::traits::TargetResolution::Failed(e.to_string()),
                    });
                    emit_write_shape_warning(&namespace, &id, &WriteShapeWarning {
                        field: format!("metadata.{}", edge.rel_type.to_lowercase()),
                        why: "edge materialization failed".to_string(),
                        skipped: "this edge materialization".to_string(),
                    });
                    crate::util::stderr_line(format_args!("[neurostrata:write-shape] edge query error: {}", e));
                }
            }

            // F6: stamp edge_sources provenance on the declaring row's metadata.
            if !resolved_edge_entries.is_empty() {
                // Dedupe identical entries.
                let mut deduped: Vec<serde_json::Value> = Vec::new();
                for e in &resolved_edge_entries {
                    if !deduped.iter().any(|d| d == e) {
                        deduped.push(e.clone());
                    }
                }
                // Build edge_sources array and merge into metadata.
                let edge_sources = serde_json::json!(deduped);
                // Read current metadata, merge edge_sources, write back.
                let read_q = format!(
                    "MATCH (m:Memory) WHERE m.namespace = '{}' AND m.id = '{}' RETURN m.metadata",
                    escape_ladybug_string(&namespace),
                    escape_ladybug_string(&id)
                );
                if let Ok(mut res) = conn.query(&read_q) {
                    // Disposition: mirror this read's failure handling (skipped on query failure; a failed row reads as no row).
                    if let Some(Ok(row)) = res.next().map(|r| r.row_result()) {
                        if let lbug::Value::String(meta_str) = &row[0] {
                            if let Ok(mut meta) = serde_json::from_str::<serde_json::Value>(meta_str) {
                                if let Some(obj) = meta.as_object_mut() {
                                    obj.insert("edge_sources".to_string(), edge_sources);
                                    let new_meta = serde_json::to_string(&meta).unwrap_or_default();
                                    let safe_new_meta = escape_ladybug_string(&new_meta);
                                    let update_q = format!(
                                        "MATCH (m:Memory) WHERE m.namespace = '{}' AND m.id = '{}' SET m.metadata = '{}'",
                                        escape_ladybug_string(&namespace),
                                        escape_ladybug_string(&id),
                                        safe_new_meta
                                    );
                                    if let Err(e) = conn.query(&update_q) {
                                        tracing::warn!("edge_sources provenance update failed for '{namespace}:{id}': {e}");
                                    }
                                }
                            }
                        }
                    }
                }
            }

            // Materialize mention edges (always delete old mention-detector rows,
            // then create fresh ones only if there are mentions to write).
            // Deleting unconditionally is required for non-ingested rows: a
            // re-upsert with no mentions must clear edges left from a previous
            // upsert that did have them. Ingested rows never carry mention edges.
            if payload.user_id != "auto-ingestor" {
                let del_q = format!(
                    "MATCH (a:Memory {{id: '{}'}})-[r:RELATES_TO]->(b:Memory) WHERE r.extractor = 'mention-detector' AND {} DELETE r",
                    escape_ladybug_string(&id),
                    non_quarantine_predicate("b")
                );
                if let Err(e) = conn.query(&del_q) {
                    tracing::warn!("stale mention-edge cleanup failed for '{namespace}:{id}': {e}");
                }
                for m in &mentions_for_write {
                    let m_safe = escape_ladybug_string(m);
                    let q = format!(
                        "MATCH (a:Memory {{id: '{}'}}), (b:Memory {{id: '{}'}}) WHERE {} AND {} CREATE (a)-[:RELATES_TO {{source: '{}', valid_from: {}, valid_to: 0, generation: 0, extractor: 'mention-detector', confidence: 1.0, evidence_id: '{}', origin: 'local'}}]->(b)",
                        escape_ladybug_string(&id),
                        m_safe,
                        non_quarantine_predicate("a"),
                        non_quarantine_predicate("b"),
                        escape_ladybug_string(&namespace),
                        edge_now,
                        escape_ladybug_string(&id),
                    );
                    if let Err(e) = conn.query(&q) {
                        tracing::warn!("mention-edge creation failed for '{namespace}:{id}': {e}");
                    }
                }
            }

            Ok(crate::traits::UpsertReport {
                id: id.clone(),
                deferred_edges,
            })
        })
        .await;
        // A retired alias must never survive in the in-memory map, even when
        // the rest of the write was refused after the retirement.
        if retired_alias.load(std::sync::atomic::Ordering::Acquire) {
            self.invalidate_legacy_aliases();
        }
        if let Ok(report) = &outcome {
            self.metrics.record(
                &ns_for_post_refresh,
                crate::telemetry::anomaly::MetricKind::MemoryCount,
                "upsert",
                chrono::Utc::now().timestamp(),
                1.0,
                std::collections::BTreeMap::new(),
            );
            // The lexical doc must address the id the write turn actually
            // chose: alias resolution or an in-place legacy row can differ
            // from the spelling the caller asked for.
            let doc = Self::lexical_doc(&ns_for_post_refresh, &report.id, &lexical_payload);
            self.lexical_apply_doc(doc);
            if prefixed_request_alias {
                self.invalidate_legacy_aliases();
            }
            if refresh_ont_after_upsert || report.id == registry_id {
                self.refresh_ontology(&ns_for_post_refresh).await;
            }
            // No caller-side first-data flip: the committing task
            // already recorded the transition inside the write closure
            // (see above), so it is recorded even when this caller was
            // released by the deadline before the write landed.
        }
        outcome
    }
}
