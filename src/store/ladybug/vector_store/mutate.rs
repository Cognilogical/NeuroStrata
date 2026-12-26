use crate::store::ladybug::{
    Arc, LadybugStore, OntologyMetadata, RelocateOutcome, RowResult, VectorStore,
    add_managed_ontology_graph_on_conn, drop_managed_ontology_graph_on_conn,
    ensure_no_dependent_managed_imports_on_conn, escape_ladybug_string, estimate_bulk_delete_bytes,
    estimate_maintenance_wal_bytes, finish_write_tx, legacy_alias_in_conn, memory_payload_in_conn,
    ontology_projection_options, ontology_projection_role, reject_embedded_namespace,
    reject_quarantine_namespace, table_exists_checked,
};
use anyhow::Result;

impl LadybugStore {
    pub(super) async fn delete_body(&self, namespace: &str, id: &str) -> Result<()> {
        reject_quarantine_namespace(namespace, "a delete")?;
        reject_embedded_namespace(namespace, "a delete")?;
        // A namespace that no release would have written is refused before
        // the write turn, so a malformed scope cannot reach a Cypher match.
        crate::domain::validate_namespace_legacy(namespace)?;
        // Reads must be able to address rows an earlier release wrote, but a
        // malformed address is refused before the turn begins.
        crate::domain::validate_id_for_read(id)?;
        let ownership = crate::domain::validate_id_for_namespace(id, namespace);
        // Keep the raw spelling and the exact spelling this namespace gives
        // the id. The requested row is deleted first: when both spellings
        // coexist, the caller asked for the raw one, not the canonical twin.
        // A foreign-prefixed id that still lives here is a pre-DR-1 anomaly
        // (e.g. a freshness flag); the delete stays scoped to this namespace
        // and must be able to clean it up. It keeps the raw spelling for that
        // fallback, and refuses with the ownership rule only when no such row
        // exists here.
        let canonical_id = match &ownership {
            Ok(()) => crate::domain::canonicalize_id_for_namespace(id, namespace)?,
            Err(_) => id.to_string(),
        };
        let namespace = namespace.to_string();
        let raw_id = id.to_string();
        // A qualified id for a row an older binary wrote bare must delete that
        // stored row, not report the qualified id missing. The lookup uses the
        // canonical spelling so a differently-cased owned prefix still finds
        // the same alias, and a foreign prefix is refused before it can be
        // laundered through an alias that belongs to this namespace.
        let stored_id = if ownership.is_ok() {
            match self.resolve_legacy_alias(&namespace, &canonical_id).await {
                Ok(Some(aliased)) => Some(aliased),
                Ok(None) => None,
                Err(error) => {
                    tracing::warn!("legacy alias lookup failed during delete: {error}");
                    None
                }
            }
        } else {
            None
        };
        let index_namespace = namespace.clone();
        let _index_id = id;
        let safe_ns_for_estimate = escape_ladybug_string(&namespace);
        let safe_id_for_estimate = escape_ladybug_string(id);
        let predicate =
            format!("m.namespace = '{safe_ns_for_estimate}' AND m.id = '{safe_id_for_estimate}'");
        let (rows, edges) = self.count_delete_targets(&predicate).await?;
        let incoming = estimate_bulk_delete_bytes(&[&namespace, id], rows, edges);
        let catalog_context = self.ontobug_catalog_on_conn();
        let outcome =
            self.write_with_deadline_recovery("deleting a memory", incoming, move |conn| {

            // Re-resolve inside the same writer turn as publication. The
            // outer lookup preserves staging-generation semantics; this
            // second lookup catches a repointed alias and refuses a protected
            // target instead of deleting or missing it through a stale id.
            let stored_id = if stored_id.is_some() {
                match legacy_alias_in_conn(conn, &namespace, &canonical_id)? {
                    Some(stored) => Some(stored),
                    None => Some(canonical_id.clone()),
                }
            } else {
                None
            };

            let safe_ns = escape_ladybug_string(&namespace);


            let exists = |candidate: &str| -> Result<bool> {
                Ok(conn
                    .query(&format!(
                        "MATCH (m:Memory) WHERE m.id = '{}' AND m.namespace = '{}' RETURN m.id LIMIT 1",
                        escape_ladybug_string(candidate),
                        safe_ns
                    ))?
                    .next()
                    .is_some())
            };
            // A silent no-op on a missing id reads as success to the caller
            // (the CLI then reports a deletion that never happened), so
            // resolve the row first and fail loudly when it is absent. The
            // requested spelling wins, then the exact spelling this namespace
            // gives the id, then the row an older binary wrote bare and the
            // alias table still points at.
            let mut candidates = vec![raw_id.clone()];
            if canonical_id != raw_id {
                candidates.push(canonical_id.clone());
            }
            if let Some(stored) = stored_id.as_ref() {
                if !candidates.contains(stored) {
                    candidates.push(stored.clone());
                }
            }
            let mut found = None;
            for candidate in &candidates {
                if exists(candidate)? {
                    found = Some(candidate.clone());
                    break;
                }
            }
            let effective_id = match found {
                Some(effective_id) => effective_id,
                None => {
                    // A foreign-prefixed id that still has a row here is a
                    // pre-DR-1 anomaly; only then is the ownership rule the
                    // reason the delete is refused.
                    if let Err(reason) = &ownership {
                        return Err(reason.clone().into());
                    }
                    anyhow::bail!("No memory with id '{}' in namespace '{}'. Note: stored ids are namespace-qualified for ingested nodes.", raw_id, namespace);
                }
            };

            // DDL stays outside the row transaction (spec §7.1). Without a
            // SchemaEntry table there can be no managed projection to drop.
            let catalog_tables = table_exists_checked(conn, "SchemaEntry")?;
            if catalog_tables {
                let catalog = ontobug::Catalog::from_database_uninitialized(
                    Arc::clone(&catalog_context.db),
                    &catalog_context.local_path,
                );
                catalog
                    .ensure_table_on(conn)
                    .map_err(|error| anyhow::anyhow!(error))?;
            }

            // `CALL table_info` is a catalog read that ends an explicit
            // transaction, so the probe happens before BEGIN.
            let legacy_aliases = table_exists_checked(conn, "LegacyIdAlias")?;
            conn.query("BEGIN TRANSACTION")?;
            let write = (|| -> Result<String> {
                let payload = memory_payload_in_conn(conn, &namespace, &effective_id)?;
                let graphs = match payload.as_ref() {
                    Some(payload) => crate::store::ontology_catalog::managed_source_graphs(
                        &namespace,
                        &effective_id,
                        payload,
                    )?,
                    None => Vec::new(),
                };
                if catalog_tables && !graphs.is_empty() {
                    let scope =
                        crate::store::ontology_catalog::namespace_projection_scope(&namespace)?;
                    let extra_identities: Vec<String> = payload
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
                            for graph in &graphs {
                                ensure_no_dependent_managed_imports_on_conn(
                                    catalog,
                                    conn,
                                    scope,
                                    graph,
                                    &extra_identities,
                                )?;
                            }
                            for graph in &graphs {
                                drop_managed_ontology_graph_on_conn(
                                    catalog, conn, scope, graph,
                                )?;
                            }
                            Ok(())
                        },
                    )?;
                }

                conn.query(&format!(
                    "MATCH (m:Memory) WHERE m.id = '{}' AND m.namespace = '{}' DETACH DELETE m",
                    escape_ladybug_string(&effective_id),
                    safe_ns
                ))?;
                // Retire any legacy identity that pointed at the row just removed.
                // A surviving mapping would send the next qualified write back to
                // this deleted bare id and recreate it.
                if legacy_aliases {
                    conn.query(&format!(
                        "MATCH (a:LegacyIdAlias) WHERE a.id = '{}' DELETE a",
                        escape_ladybug_string(&effective_id)
                    ))?;
                }
                Ok(effective_id)
            })();
            finish_write_tx(conn, write)
        })
        .await;
        match outcome {
            Ok(effective_id) => {
                // Only the row that was actually deleted owns a lexical
                // document. The raw and canonical spellings may be separate
                // live rows (for example `Probe::row` and `probe::row`), and
                // every write path keys the document by the stored id, so
                // removing another spelling would erase a surviving row from
                // search while leaving it in the graph.
                self.lexical_remove_doc(&index_namespace, &effective_id);
                self.invalidate_legacy_aliases();
                self.refresh_ontology(&index_namespace).await;
                Ok(())
            }
            Err(error) => Err(error),
        }
    }

    pub(super) async fn relocate_body(
        &self,
        id: &str,
        from: &str,
        to: &str,
    ) -> Result<RelocateOutcome> {
        // Source, destination and id are validated before the row is read or
        // moved, so a malformed destination cannot half-apply a relocation.
        // A bare file-path id written by an earlier release stays relocatable,
        // but only when that row already exists: the legacy shape is a read
        // compatibility gate, never a licence to create a new one.
        crate::domain::validate_namespace(from)?;
        crate::domain::validate_namespace(to)?;
        crate::domain::validate_id_for_read(id)?;
        crate::domain::validate_id_for_namespace(id, from)?;
        // An owned prefix is re-spelled with the exact source namespace before
        // the lookup; an older row may still sit under the raw spelling, so
        // that spelling remains the fallback below.
        let canonical_id = crate::domain::canonicalize_id_for_namespace(id, from)?;
        let strict_id = crate::domain::validate_id(&canonical_id);
        let legacy_source = strict_id.is_err();
        // A quarantined row is not tenant data in any direction: neither its
        // source nor its destination may be the reserved namespace (#7).
        reject_quarantine_namespace(from, "relocating out of the namespace")?;
        reject_embedded_namespace(from, "relocating out of the namespace")?;
        reject_quarantine_namespace(to, "relocating into the namespace")?;
        reject_embedded_namespace(to, "relocating into the namespace")?;
        if !legacy_source && from == to {
            // A strict id in its own namespace is a no-op: no store read.
            return Ok(RelocateOutcome::SameNamespace);
        }
        let effective = match self.get(from, &canonical_id).await? {
            Some((_, payload)) => Some((canonical_id.clone(), payload)),
            None if canonical_id != id => self
                .get(from, id)
                .await?
                .map(|(_, payload)| (id.to_string(), payload)),
            None => None,
        };
        let (effective_id, payload) = match effective {
            Some(found) => found,
            None => {
                // A legacy-shaped id may only move if that row exists. The
                // refusal keeps the DR-2 rule as its reason for both a
                // same-namespace call and a cross-namespace move.
                if legacy_source {
                    return Err(strict_id
                        .expect_err("legacy_source implies strict failure")
                        .into());
                }
                return Ok(RelocateOutcome::NotFound);
            }
        };
        if from == to {
            // Existence proved for a legacy id; there is nowhere to move it.
            return Ok(RelocateOutcome::SameNamespace);
        }
        // An ingested node's id names the namespace that owns it, and the next
        // ingest of that namespace would MERGE onto the moved row and update it
        // where it now sits -- the cross-project theft qualified ids exist to stop.
        if payload.user_id == "auto-ingestor"
            || effective_id.contains(crate::parser::ingest::NAMESPACE_SEPARATOR)
        {
            return Ok(RelocateOutcome::Ingested);
        }

        let index_id = effective_id.clone();
        let index_from = from.to_string();
        let index_to = to.to_string();
        let preflight_managed = payload.memory_type
            == crate::store::ontology_catalog::ONTOLOGY_MEMORY_TYPE
            || crate::registry::is_registry_row_payload(&effective_id, from, &payload);
        let catalog_context = self.ontobug_catalog_on_conn();
        let (id, from, to) = (effective_id, from.to_string(), to.to_string());
        let incoming = estimate_maintenance_wal_bytes(&[&id, &from, &to], 1);
        let outcome =
            self.write_with_deadline_within_cap("moving a memory", Some(incoming), move |conn| {

            // One statement, so there is no moment at which the memory exists in
            // neither namespace, and the row keeps its id, vector and edges.
            // VERIFY the row actually sat in `from` before claiming the move:
            // the SET clause matches-and-mutates silently, so without this the
            // Tantivy index would be rewritten for a row that never moved.
            let exists_query = format!(
                "MATCH (m:Memory) WHERE m.id = '{}' AND m.namespace = '{}' AND m.user_id <> 'auto-ingestor' RETURN m.user_id",
                escape_ladybug_string(&id),
                escape_ladybug_string(&from)
            );
            let present = {
                let mut rows = conn.query(&exists_query)?;
                rows.next().map(|r| r.row_result()).transpose()?.is_some()
            };
            if !present {
                return Ok(RelocateOutcome::NotFound);
            }

            // DDL stays outside the row transaction (spec §7.1). A managed
            // source or destination needs the catalog tables even when the
            // source projection was never created.
            let catalog_tables = if preflight_managed {
                let catalog = ontobug::Catalog::from_database_uninitialized(
                    Arc::clone(&catalog_context.db),
                    &catalog_context.local_path,
                );
                catalog
                    .ensure_table_on(conn)
                    .map_err(|error| anyhow::anyhow!(error))?;
                true
            } else {
                table_exists_checked(conn, "SchemaEntry")?
            };

            conn.query("BEGIN TRANSACTION")?;
            let moved = (|| -> Result<RelocateOutcome> {
                let moved_payload = memory_payload_in_conn(conn, &from, &id)?.ok_or_else(|| {
                    anyhow::anyhow!(
                        "memory '{}' disappeared from namespace '{}' during relocation",
                        id,
                        from
                    )
                })?;
                let source_graphs = crate::store::ontology_catalog::managed_source_graphs(
                    &from,
                    &id,
                    &moved_payload,
                )?;
                let destination_ontology =
                    crate::store::ontology_catalog::ontology_projection_document(
                        &to,
                        &id,
                        &moved_payload,
                    )?;
                let destination_registry =
                    crate::store::ontology_catalog::registry_projection_document(
                        &to,
                        &id,
                        &moved_payload,
                    )?;

                if catalog_tables
                    && (!source_graphs.is_empty()
                        || destination_ontology.is_some()
                        || destination_registry.is_some())
                {
                    let extra_identities: Vec<String> =
                        OntologyMetadata::from_metadata(&moved_payload.metadata)
                            .ok()
                            .and_then(|metadata| metadata.ontology_iri)
                            .into_iter()
                            .collect();
                    let source_scope =
                        crate::store::ontology_catalog::namespace_projection_scope(&from)?;
                    Self::with_ontobug_catalog_on_conn(
                        &catalog_context,
                        conn,
                        &source_scope,
                        |catalog, conn, scope| {
                            for graph in &source_graphs {
                                ensure_no_dependent_managed_imports_on_conn(
                                    catalog,
                                    conn,
                                    scope,
                                    graph,
                                    &extra_identities,
                                )?;
                            }
                            for graph in &source_graphs {
                                drop_managed_ontology_graph_on_conn(
                                    catalog, conn, scope, graph,
                                )?;
                            }
                            Ok(())
                        },
                    )?;
                    let destination_scope =
                        crate::store::ontology_catalog::namespace_projection_scope(&to)?;
                    Self::with_ontobug_catalog_on_conn(
                        &catalog_context,
                        conn,
                        &destination_scope,
                        |catalog, conn, scope| {
                            if let Some((graph, document, metadata)) = &destination_ontology {
                                let options = ontology_projection_options(metadata);
                                add_managed_ontology_graph_on_conn(
                                    catalog,
                                    conn,
                                    scope,
                                    graph,
                                    document,
                                    ontology_projection_role(metadata),
                                    &options,
                                )?;
                            }
                            if let Some((graph, document)) = &destination_registry {
                                add_managed_ontology_graph_on_conn(
                                    catalog,
                                    conn,
                                    scope,
                                    graph,
                                    document,
                                    ontobug::SchemaRole::Shacl,
                                    &ontobug::AddOptions::default(),
                                )?;
                            }
                            Ok(())
                        },
                    )?;
                }

                let query = format!(
                    "MATCH (m:Memory) WHERE m.id = '{}' AND m.namespace = '{}' AND m.user_id <> 'auto-ingestor' SET m.namespace = '{}'",
                    escape_ladybug_string(&id),
                    escape_ladybug_string(&from),
                    escape_ladybug_string(&to)
                );
                conn.query(&query)?;
                Ok(RelocateOutcome::Moved)
            })();
            finish_write_tx(conn, moved)
        })
        .await;
        if matches!(outcome, Ok(RelocateOutcome::Moved)) {
            self.lexical_remove_doc(&index_from, &index_id);
            let mut doc = Self::lexical_doc(&index_to, &index_id, &payload);
            doc.namespace = index_to.clone();
            self.lexical_apply_doc(doc);
            // Both caches changed: the source lost a row and the destination
            // gained one, so refresh after the projection transaction commits.
            self.refresh_ontology(&index_from).await;
            self.refresh_ontology(&index_to).await;
        }
        outcome
    }
}
