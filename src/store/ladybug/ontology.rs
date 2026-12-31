use super::active_registry_row_in_conn;
use super::check_ontology_source_bounds;
use super::escape_ladybug_string;
use super::finish_write_tx;
use super::memory_payload_in_conn;
use super::parse_ontology_source;
use super::source_bytes;
use super::strip_iri_token;
use super::table_exists_checked;
use super::write_turn_budget;
use super::Arc;
use super::BTreeSet;
use super::Connection;
use super::Database;
use super::Dirty;
use super::GraphName;
use super::HashMap;
use super::LadybugStore;
use super::ManagedOntologyGraphId;
use super::MarkDirtyOnDrop;
use super::MemoryPayload;
use super::NamedNode;
use super::NamespaceProjectionScope;
use super::OntologyMetadata;
use super::OntologySchemaRole;
use super::PathBuf;
use super::ProvenancedEdge;
use super::Result;
use super::RowResult;
use super::Value;
use super::ONTOLOGY_MEMORY_TYPE;
use super::QUARANTINE_NAMESPACE;
#[cfg(test)]
use crate::store::ladybug::fault_injection;
#[cfg(test)]
use crate::store::ladybug::managed_projection_probe;
use oxrdf::GraphNameRef;

/// One authoritative managed source the catalog should be projecting.
struct AuthoritativeCatalogSource {
    pub(super) graph: ManagedOntologyGraphId,
    pub(super) document: std::result::Result<Vec<u8>, String>,
    pub(super) role: ontobug::SchemaRole,
    pub(super) options: ontobug::AddOptions,
}

impl AuthoritativeCatalogSource {
    fn shacl(graph: ManagedOntologyGraphId, document: Vec<u8>) -> Self {
        Self {
            graph,
            document: Ok(document),
            role: ontobug::SchemaRole::Shacl,
            options: ontobug::AddOptions::default(),
        }
    }
}

/// Namespace keys read per discovery page. The batch size is fixed at 256;
/// keyset pagination means there is no total-row cap.
const CATALOG_DISCOVERY_PAGE_SIZE: usize = 256;

impl LadybugStore {
    /// Snapshot the store state
    /// [`Self::with_ontobug_catalog_on_conn`] needs for a caller-owned
    /// connection.
    pub(crate) fn ontobug_catalog_on_conn(&self) -> OntobugCatalogOnConn {
        OntobugCatalogOnConn {
            dirty: Arc::clone(&self.dirty),
            db: Arc::clone(&self.db),
            local_path: self.local_path.clone(),
        }
    }

    /// Executes `f` against an `ontobug::Catalog` while holding `self.write_lock`
    /// across both schema initialization and the caller's catalog operation.
    ///
    /// Only the explicit catalog `project` operator command uses this wrapper:
    /// ordinary reads use [`Self::ontology_catalog_read`] and ordinary source
    /// mutations use [`Self::with_ontobug_catalog_on_conn`].
    pub async fn with_ontobug_catalog<F, R>(&self, f: F) -> anyhow::Result<R>
    where
        F: FnOnce(&mut ontobug::Catalog) -> ontobug::Result<R>,
    {
        let _guard = self
            .acquire_write_turn_within(
                "updating the ontobug catalog",
                write_turn_budget(),
                std::panic::Location::caller(),
            )
            .await?;
        // Constructed only after the turn is held: a caller that gave up while
        // queued returns above and marks nothing, while schema init or a caller
        // mutation that ends in an error still leaves the flag set for a
        // checkpoint to flush.
        let _dirty = MarkDirtyOnDrop {
            dirty: Arc::clone(&self.dirty),
        };
        let mut catalog = ontobug::Catalog::from_database(self.db.clone(), &self.local_path)
            .map_err(|e| anyhow::anyhow!(e))?;
        f(&mut catalog).map_err(|e| anyhow::anyhow!(e))
    }

    /// Run catalog work on a connection and transaction the caller already
    /// owns. No write turn is taken here and no connection is opened: the
    /// helper only carries the store's database handle, path and dirty flag
    /// into the caller's existing write callback.
    pub(crate) fn with_ontobug_catalog_on_conn<T, F>(
        context: &OntobugCatalogOnConn,
        conn: &Connection<'_>,
        scope: &NamespaceProjectionScope,
        f: F,
    ) -> anyhow::Result<T>
    where
        F: FnOnce(
            &ontobug::Catalog,
            &Connection<'_>,
            &NamespaceProjectionScope,
        ) -> ontobug::Result<T>,
    {
        Self::with_ontobug_catalog_on_conn_inner(
            Arc::clone(&context.dirty),
            Arc::clone(&context.db),
            context.local_path.clone(),
            conn,
            scope,
            f,
        )
    }

    /// The body of [`Self::with_ontobug_catalog_on_conn`], taking the pieces a
    /// `'static` write closure can capture instead of `&self`.
    fn with_ontobug_catalog_on_conn_inner<T, F>(
        dirty: Arc<Dirty>,
        db: Arc<Database>,
        local_path: PathBuf,
        conn: &Connection<'_>,
        scope: &NamespaceProjectionScope,
        f: F,
    ) -> anyhow::Result<T>
    where
        F: FnOnce(
            &ontobug::Catalog,
            &Connection<'_>,
            &NamespaceProjectionScope,
        ) -> ontobug::Result<T>,
    {
        // Marked before the callback can mutate anything: an error after a
        // partial projection still leaves a checkpoint to flush the WAL.
        dirty.mark();
        let catalog = ontobug::Catalog::from_database_uninitialized(db, &local_path);
        f(&catalog, conn, scope).map_err(|e| anyhow::anyhow!(e))
    }

    /// Answer one `status`/`verify`/`graphs` catalog read.
    ///
    /// The caller validates the namespace and resolves the principal. This
    /// method never takes the catalog write wrapper, runs DDL or marks the
    /// store dirty: after a schema-ready probe it reads over the ordinary read
    /// connection, so a fresh or absent catalog is answered, never created.
    /// Namespace-scoped entries are filtered by ReBAC here; the shared
    /// embedded manifest stays readable by everyone.
    pub async fn ontology_catalog_read(
        &self,
        namespace: &str,
        request: crate::store::ontology_catalog::CatalogReadRequest,
        principal: &str,
    ) -> Result<Value> {
        use crate::store::ontology_catalog as catalog_surface;
        if catalog_surface::is_reserved_projection_namespace(namespace) {
            return Ok(catalog_surface::catalog_refused_reply(
                request.action,
                namespace,
                "QUARANTINE_NAMESPACE",
                "the migration quarantine namespace has no ontology catalog",
            ));
        }
        let namespace_owned = namespace.to_string();
        let principal_owned = principal.to_string();
        let db = Arc::clone(&self.db);
        let local_path = self.local_path.clone();
        self.with_conn(move |conn: &Connection| -> Result<Value> {
            if !table_exists_checked(conn, "SchemaEntry")? {
                return Ok(catalog_surface::catalog_uninitialized_reply(
                    request.action,
                    &namespace_owned,
                ));
            }
            let catalog =
                ontobug::Catalog::from_database_uninitialized(Arc::clone(&db), &local_path);
            let scope = catalog_surface::namespace_projection_scope(&namespace_owned)
                .map_err(|error| anyhow::anyhow!(error))?;
            let now_ts = chrono::Utc::now().timestamp();
            let registry = active_registry_row_in_conn(conn, &namespace_owned, now_ts)?
                .map(|(_registry_id, payload)| payload);
            let namespace_readable = registry.as_ref().is_some_and(|payload| {
                crate::rebac::can_read_memory(&principal_owned, &payload.user_id, &payload.metadata)
            });
            // A namespace-scoped graph is readable through its own source row's
            // policy; when the row is gone, only the namespace registry policy
            // can speak for it. Missing or unreadable rows never become visible.
            //
            // `effective_source_id` is the identity the catalog stored beside
            // the graph. Parsing a graph IRI cannot recover it: a memory IRI
            // carries only a hash and a relocated registry IRI the namespace
            // formula. Authoritative sources already carry their effective id,
            // so they pass `None`; entries pass their stored `sourceId`.
            let readable = |graph: &ManagedOntologyGraphId,
                            effective_source_id: Option<&str>|
             -> Result<bool> {
                if graph.source_kind()
                    == crate::store::ontology_catalog::ManagedOntologySourceKind::EmbeddedShacl
                {
                    return Ok(true);
                }
                let source_id = effective_source_id
                    .filter(|id| !id.trim().is_empty())
                    .unwrap_or_else(|| graph.source_id());
                if let Some(payload) = memory_payload_in_conn(conn, &namespace_owned, source_id)? {
                    return Ok(crate::rebac::can_read_memory(
                        &principal_owned,
                        &payload.user_id,
                        &payload.metadata,
                    ));
                }
                Ok(namespace_readable)
            };
            let in_scope = |graph: &ManagedOntologyGraphId| {
                graph.source_kind()
                    == crate::store::ontology_catalog::ManagedOntologySourceKind::EmbeddedShacl
                    || graph.namespace_key() == scope.namespace_key
            };

            let entries = stored_catalog_entries(conn, &catalog)?;
            let sources = load_authoritative_catalog_sources(conn, &namespace_owned)?;
            let mut source_map: HashMap<String, &AuthoritativeCatalogSource> = HashMap::new();
            for source in &sources {
                if readable(&source.graph, None)? {
                    source_map.insert(source.graph.graph_iri().to_string(), source);
                }
            }

            let mut visible_entries: Vec<crate::store::ontology_catalog::CatalogGraphEntry> =
                Vec::new();
            for entry in &entries {
                let Some(graph) = ManagedOntologyGraphId::parse(&entry.graph_iri) else {
                    continue;
                };
                if !in_scope(&graph) || !readable(&graph, Some(entry.source_id.as_str()))? {
                    continue;
                }
                let mut drift = Vec::new();
                match source_map.get(entry.graph_iri.as_str()) {
                    None => drift.push(catalog_surface::DRIFT_MISSING_SOURCE.to_string()),
                    Some(source) => match &source.document {
                        Err(_) => drift.push(catalog_surface::DRIFT_INVALID_SOURCE.to_string()),
                        Ok(document) => {
                            if entry.sha256 != catalog_surface::sha256_hex(document) {
                                drift.push(catalog_surface::DRIFT_STALE_HASH.to_string());
                            }
                            let expected = catalog_surface::projected_statement_count(
                                &entry.graph_iri,
                                document,
                            )
                            .map_err(|error| {
                                anyhow::anyhow!("cannot verify {}: {error}", entry.graph_iri)
                            })?;
                            if catalog_projection_statement_count(conn, &entry.graph_iri)?
                                != expected
                            {
                                drift.push(catalog_surface::DRIFT_MISSING_PROJECTION.to_string());
                            }
                        }
                    },
                }
                visible_entries.push(catalog_surface::CatalogGraphEntry {
                    graph_iri: entry.graph_iri.clone(),
                    source_kind: entry.source_kind.clone(),
                    source_id: entry.source_id.clone(),
                    projector_version: entry.projector_version.clone(),
                    sha256: entry.sha256.clone(),
                    drift,
                });
            }
            visible_entries.sort_by(|a, b| a.graph_iri.cmp(&b.graph_iri));

            if request.action == catalog_surface::CatalogAction::Verify {
                let mut findings: Vec<catalog_surface::CatalogDriftFinding> = Vec::new();
                // Like `readable`, the filter compares the effective source id
                // when the caller has it (entries) and the graph's own id
                // otherwise (authoritative sources).
                let matches_filter =
                    |graph: &ManagedOntologyGraphId, effective_source_id: Option<&str>| {
                        let source_id = effective_source_id
                            .filter(|id| !id.trim().is_empty())
                            .unwrap_or_else(|| graph.source_id());
                        request
                            .graph_iri
                            .as_deref()
                            .is_none_or(|iri| iri == graph.graph_iri())
                            && request
                                .source_id
                                .as_deref()
                                .is_none_or(|id| id == source_id)
                    };
                for source in &sources {
                    if !readable(&source.graph, None)? || !matches_filter(&source.graph, None) {
                        continue;
                    }
                    let stored = entries
                        .iter()
                        .find(|entry| entry.graph_iri == source.graph.graph_iri());
                    let code = match &source.document {
                        Err(_) => Some(catalog_surface::DRIFT_INVALID_SOURCE),
                        Ok(document) => {
                            let expected = catalog_surface::projected_statement_count(
                                source.graph.graph_iri(),
                                document,
                            )
                            .map_err(|error| {
                                anyhow::anyhow!(
                                    "cannot verify {}: {error}",
                                    source.graph.graph_iri()
                                )
                            })?;
                            match stored {
                                None => Some(catalog_surface::DRIFT_MISSING_PROJECTION),
                                Some(entry)
                                    if entry.sha256 != catalog_surface::sha256_hex(document) =>
                                {
                                    Some(catalog_surface::DRIFT_STALE_HASH)
                                }
                                Some(_)
                                    if catalog_projection_statement_count(
                                        conn,
                                        source.graph.graph_iri(),
                                    )? != expected =>
                                {
                                    Some(catalog_surface::DRIFT_MISSING_PROJECTION)
                                }
                                Some(_) => None,
                            }
                        }
                    };
                    if let Some(code) = code {
                        findings.push(catalog_surface::CatalogDriftFinding {
                            graph_iri: source.graph.graph_iri().to_string(),
                            source_kind: source.graph.source_kind().as_str().to_string(),
                            source_id: source.graph.source_id().to_string(),
                            code: code.to_string(),
                        });
                    }
                }
                for entry in &entries {
                    let Some(graph) = ManagedOntologyGraphId::parse(&entry.graph_iri) else {
                        continue;
                    };
                    if !in_scope(&graph)
                        || !readable(&graph, Some(entry.source_id.as_str()))?
                        || !matches_filter(&graph, Some(entry.source_id.as_str()))
                        || sources
                            .iter()
                            .any(|source| source.graph.graph_iri() == entry.graph_iri)
                    {
                        continue;
                    }
                    findings.push(catalog_surface::CatalogDriftFinding {
                        graph_iri: entry.graph_iri.clone(),
                        source_kind: entry.source_kind.clone(),
                        source_id: entry.source_id.clone(),
                        code: catalog_surface::DRIFT_MISSING_SOURCE.to_string(),
                    });
                }
                findings.sort_by(|a, b| {
                    (a.graph_iri.as_str(), a.code.as_str())
                        .cmp(&(b.graph_iri.as_str(), b.code.as_str()))
                });
                findings.dedup_by(|a, b| a.graph_iri == b.graph_iri && a.code == b.code);
                return Ok(catalog_surface::catalog_read_reply(
                    request.action,
                    &namespace_owned,
                    &[],
                    &findings,
                    request.include_graphs,
                ));
            }

            let total = visible_entries.len();
            if let Some(prefix) = &request.prefix {
                visible_entries.retain(|entry| entry.graph_iri.starts_with(prefix.as_str()));
            }
            visible_entries.truncate(request.graph_limit());
            let shown: &[crate::store::ontology_catalog::CatalogGraphEntry] = if request.action
                == catalog_surface::CatalogAction::Status
                && !request.include_graphs
            {
                &[]
            } else {
                &visible_entries
            };
            let mut reply = catalog_surface::catalog_read_reply(
                request.action,
                &namespace_owned,
                shown,
                &[],
                request.include_graphs,
            );
            if request.action == catalog_surface::CatalogAction::Status {
                reply["graph_count"] = serde_json::json!(total);
            }
            Ok(reply)
        })
        .await
    }

    /// Reconcile or rebuild the managed catalog from authoritative sources.
    ///
    /// `project` is the one catalog operation that may run DDL: it takes the
    /// write turn through [`Self::with_ontobug_catalog`], marks the store dirty
    /// and mutates inside that turn. Authorization is decided before the turn,
    /// so a denied request creates nothing.
    pub async fn ontology_catalog_project(
        &self,
        namespace: &str,
        mode: crate::store::ontology_catalog::CatalogProjectMode,
        source: crate::store::ontology_catalog::CatalogProjectSource,
        principal: &str,
    ) -> Result<Value> {
        use crate::store::ontology_catalog as catalog_surface;
        if catalog_surface::is_reserved_projection_namespace(namespace) {
            return Ok(catalog_surface::catalog_refused_reply(
                catalog_surface::CatalogAction::Project,
                namespace,
                "QUARANTINE_NAMESPACE",
                "the migration quarantine namespace has no ontology catalog",
            ));
        }
        let namespace_owned = namespace.to_string();
        let principal_owned = principal.to_string();
        let registry = {
            let namespace_for_read = namespace_owned.clone();
            self.with_conn(move |conn: &Connection| -> Result<Option<MemoryPayload>> {
                let now_ts = chrono::Utc::now().timestamp();
                Ok(
                    active_registry_row_in_conn(conn, &namespace_for_read, now_ts)?
                        .map(|(_registry_id, payload)| payload),
                )
            })
            .await?
        };
        let authorized = match registry {
            Some(payload) => crate::rebac::can_write_memory(
                &principal_owned,
                &payload.user_id,
                &payload.metadata,
            ),
            None => crate::rebac::can_write_namespace(self, namespace, Some(&principal_owned)),
        };
        if !authorized {
            return Ok(catalog_surface::catalog_refused_reply(
                catalog_surface::CatalogAction::Project,
                namespace,
                "FORBIDDEN",
                "project requires an editor or admin role",
            ));
        }

        self.with_ontobug_catalog(
            move |catalog: &mut ontobug::Catalog| -> ontobug::Result<Value> {
                let conn = catalog.connect()?;
                let scope = catalog_surface::namespace_projection_scope(&namespace_owned)
                    .map_err(|error| ontobug::Error::Other(error.to_string()))?;
                let sources = load_authoritative_catalog_sources(&conn, &namespace_owned)
                    .map_err(|error| ontobug::Error::Other(error.to_string()))?;
                let selected: Vec<AuthoritativeCatalogSource> = sources
                    .into_iter()
                    .filter(|candidate| source.includes(candidate.graph.source_kind()))
                    .collect();
                for candidate in &selected {
                    if let Err(error) = &candidate.document {
                        return Err(ontobug::Error::Other(format!(
                            "cannot project {}: {error}",
                            candidate.graph.graph_iri()
                        )));
                    }
                }
                let entries = stored_catalog_entries(&conn, catalog)
                    .map_err(|error| ontobug::Error::Other(error.to_string()))?;
                let mut projected = Vec::new();
                let mut skipped = Vec::new();
                let mut dropped = Vec::new();
                for candidate in selected {
                    let document = candidate
                        .document
                        .expect("invalid selected sources were refused above");
                    let graph_iri = candidate.graph.graph_iri().to_string();
                    let existing = entries.iter().find(|entry| entry.graph_iri == graph_iri);
                    let expected =
                        catalog_surface::projected_statement_count(&graph_iri, &document)
                            .map_err(|error| ontobug::Error::Other(error.to_string()))?;
                    let stored_statements = if existing.is_some() {
                        catalog_projection_statement_count(&conn, &graph_iri)
                            .map_err(|error| ontobug::Error::Other(error.to_string()))?
                    } else {
                        0
                    };
                    let matching = existing.is_some_and(|entry| {
                        entry.sha256 == catalog_surface::sha256_hex(&document)
                            && entry.projector_version == ontobug::ladybug::PROJECTOR_VERSION
                            && stored_statements == expected
                    });
                    if mode == catalog_surface::CatalogProjectMode::Reconcile && matching {
                        skipped.push(graph_iri);
                        continue;
                    }
                    if existing.is_some() {
                        drop_managed_ontology_graph_on_conn(
                            catalog,
                            &conn,
                            &scope,
                            &candidate.graph,
                        )?;
                        dropped.push(graph_iri.clone());
                    }
                    add_managed_ontology_graph_on_conn(
                        catalog,
                        &conn,
                        &scope,
                        &candidate.graph,
                        &document,
                        candidate.role,
                        &candidate.options,
                    )?;
                    projected.push(graph_iri);
                }
                Ok(serde_json::json!({
                    "action": "project",
                    "namespace": namespace_owned,
                    "initialized": true,
                    "ok": true,
                    "mode": mode.as_str(),
                    "source": source.as_str(),
                    "projected": projected,
                    "skipped": skipped,
                    "dropped": dropped,
                }))
            },
        )
        .await
    }

    /// Discover every namespace that owns catalog state: registry rows,
    /// ontology rows, and managed `SchemaEntry` graph IRIs, paged by namespace
    /// key in batches of 256 with no total-row cap.
    pub(crate) async fn discover_ontology_catalog_namespaces(&self) -> Result<Vec<String>> {
        let mut namespaces: BTreeSet<String> = BTreeSet::new();
        let registry_marker = escape_ladybug_string("\"domain_registry\"");
        let registry_pages = self
            .catalog_discovery_page(|after| match after {
                Some(after) => format!(
                    "MATCH (m:Memory) WHERE m.metadata CONTAINS '{}' AND m.namespace > '{}' \
                     RETURN DISTINCT m.namespace ORDER BY m.namespace LIMIT {}",
                    registry_marker,
                    escape_ladybug_string(after),
                    CATALOG_DISCOVERY_PAGE_SIZE
                ),
                None => format!(
                    "MATCH (m:Memory) WHERE m.metadata CONTAINS '{}' \
                     RETURN DISTINCT m.namespace ORDER BY m.namespace LIMIT {}",
                    registry_marker, CATALOG_DISCOVERY_PAGE_SIZE
                ),
            })
            .await?;
        namespaces.extend(registry_pages);

        let ontology_type = escape_ladybug_string(ONTOLOGY_MEMORY_TYPE);
        let ontology_pages = self
            .catalog_discovery_page(|after| match after {
                Some(after) => format!(
                    "MATCH (m:Memory) WHERE m.memory_type = '{}' AND m.namespace > '{}' \
                     RETURN DISTINCT m.namespace ORDER BY m.namespace LIMIT {}",
                    ontology_type,
                    escape_ladybug_string(after),
                    CATALOG_DISCOVERY_PAGE_SIZE
                ),
                None => format!(
                    "MATCH (m:Memory) WHERE m.memory_type = '{}' \
                     RETURN DISTINCT m.namespace ORDER BY m.namespace LIMIT {}",
                    ontology_type, CATALOG_DISCOVERY_PAGE_SIZE
                ),
            })
            .await?;
        namespaces.extend(ontology_pages);

        // A namespace whose Memory rows are already gone survives only as its
        // managed SchemaEntry graphs; discovering them is what lets reopen
        // reconcile drop the stale projection.
        let schema_entries_present = self
            .with_conn(|conn| table_exists_checked(conn, "SchemaEntry"))
            .await?;
        if schema_entries_present {
            let graph_pages = self
                .catalog_discovery_page(|after| match after {
                    Some(after) => format!(
                        "MATCH (e:SchemaEntry) WHERE e.graph > '{}' RETURN e.graph \
                         ORDER BY e.graph LIMIT {}",
                        escape_ladybug_string(after),
                        CATALOG_DISCOVERY_PAGE_SIZE
                    ),
                    None => format!(
                        "MATCH (e:SchemaEntry) RETURN e.graph ORDER BY e.graph LIMIT {}",
                        CATALOG_DISCOVERY_PAGE_SIZE
                    ),
                })
                .await?;
            for graph_iri in graph_pages {
                if let Some(namespace) =
                    ManagedOntologyGraphId::parse(&graph_iri).and_then(|graph| graph.namespace())
                {
                    namespaces.insert(namespace);
                }
            }
        }

        Ok(namespaces.into_iter().collect())
    }

    /// Page one keyset query by its string key until a short page. The query
    /// builder receives the last key of the previous page, so rows are never
    /// skipped or repeated and there is no total-row cap.
    async fn catalog_discovery_page<F>(&self, query: F) -> Result<BTreeSet<String>>
    where
        F: Fn(Option<&str>) -> String,
    {
        let mut found = BTreeSet::new();
        let mut after: Option<String> = None;
        loop {
            let statement = query(after.as_deref());
            let page: Vec<String> = self
                .with_conn(move |conn| {
                    let mut values = Vec::new();
                    for row in conn.query(&statement)? {
                        let row = row.row_result()?;
                        values.push(catalog_column_value(&row, 0));
                    }
                    Ok(values)
                })
                .await?;
            let short = page.len() < CATALOG_DISCOVERY_PAGE_SIZE;
            for value in page {
                after = Some(value.clone());
                found.insert(value);
            }
            if short {
                return Ok(found);
            }
        }
    }

    /// Eagerly reconcile every managed ontology projection before the daemon
    /// serves. Runs only after `VectorStore::init` attested the store, takes one
    /// write turn and one transaction per scope, and never touches an
    /// authoritative `Memory` row.
    pub(crate) async fn reconcile_ontology_catalog_on_startup(&self) -> Result<()> {
        if !self.schema_ready.load(std::sync::atomic::Ordering::Acquire) {
            anyhow::bail!(
                "ontology catalog reconcile requires a completed VectorStore::init attestation \
                 before it may run catalog DDL; call init first"
            );
        }
        let namespaces = self.discover_ontology_catalog_namespaces().await?;
        // Shared embedded graphs are physically singular: reconcile them once
        // in their own storage scope before any namespace page.
        self.reconcile_ontology_catalog_scope("_embedded", true)
            .await?;
        for namespace in namespaces {
            if crate::store::ontology_catalog::is_reserved_projection_namespace(&namespace) {
                // Migration quarantine is recovery evidence, never a
                // projection target; startup does not fail because such rows
                // exist, and it never projects them.
                continue;
            }
            self.reconcile_ontology_catalog_scope(&namespace, false)
                .await?;
        }
        Ok(())
    }

    /// Reconcile one scope in one write turn and one transaction.
    async fn reconcile_ontology_catalog_scope(
        &self,
        namespace: &str,
        embedded_only: bool,
    ) -> Result<()> {
        let namespace = namespace.to_string();
        self.with_ontobug_catalog(move |catalog| {
            let scope = NamespaceProjectionScope::new(&namespace);
            let conn = catalog.connect()?;
            conn.query("BEGIN TRANSACTION").map_err(|error| {
                ontobug::Error::Other(format!("begin ontology catalog reconcile: {error}"))
            })?;
            let outcome =
                reconcile_managed_graphs_in_tx(catalog, &conn, &scope, &namespace, embedded_only);
            finish_write_tx(&conn, outcome)
                .map_err(|error| ontobug::Error::Other(format!("{error:#}")))
        })
        .await
    }

    pub async fn list_edges(&self, namespace: &str) -> Result<Vec<ProvenancedEdge>> {
        // `#8`: quarantined edges are recovery evidence, never ordinary graph
        // data.
        if namespace == QUARANTINE_NAMESPACE {
            return Ok(Vec::new());
        }
        let namespace_owned = namespace.to_string();
        self.with_conn(move |conn: &Connection| -> Result<Vec<ProvenancedEdge>> {
            let safe_ns = escape_ladybug_string(&namespace_owned);
            let mut out: Vec<ProvenancedEdge> =
                Vec::new();
            let tables = ["RELATES_TO", "CONTAINS", "GOVERNS", "EXTRACTED_FROM", "DEPENDS_ON"];
            for table in tables {
                let query = format!(
                    "MATCH (a:Memory)-[r:{}]->(b:Memory) WHERE a.namespace = '{}' AND b.namespace = '{}' RETURN a.id, b.id, r.source, r.valid_from, r.valid_to, r.generation, r.extractor",
                    table, safe_ns, safe_ns
                );
                let rows = conn.query(&query).map_err(|e| {
                    anyhow::anyhow!(
                        "list_edges query failed for table {table} in namespace '{namespace_owned}': {e}"
                    )
                })?;
                for row in rows {
                    // A failed row is a failed scan: a truncated edge list
                    // would project an incomplete graph.
                    let row = row.row_result()?;
                    let from = format!("{}", row[0]);
                    let to = format!("{}", row[1]);
                    let source = match format!("{}", row[2]).as_str() {
                        "" | "null" => None,
                        s => Some(s.to_string()),
                    };
                    let valid_from = format!("{}", row[3]).parse::<i64>().ok();
                    let valid_to = format!("{}", row[4]).parse::<i64>().ok();
                    let gen = format!("{}", row[5]).parse::<i64>().ok();
                    let extractor = match format!("{}", row[6]).as_str() {
                        "" | "null" => None,
                        s => Some(s.to_string()),
                    };
                    out.push((
                        from,
                        table.to_string(),
                        to,
                        Some(crate::rdf::EdgeProvenance {
                            source,
                            valid_from,
                            valid_to,
                            generation: gen,
                            extractor,
                        }),
                    ));
                }
            }
            Ok(out)
        })
        .await
    }

    pub async fn project_namespace_rdf(
        &self,
        namespace: &str,
        tier: crate::rdf::Tier,
        generation: u64,
    ) -> Result<Vec<crate::rdf::Quad>> {
        // `#8`: the recovery namespace has no RDF projection.
        if namespace == QUARANTINE_NAMESPACE {
            return Ok(Vec::new());
        }
        let memories = crate::traits::VectorStore::list(self, namespace, None, None).await?;
        let rows: Vec<(String, crate::traits::MemoryPayload)> =
            memories.into_iter().map(|m| (m.id, m.payload)).collect();
        let edges = self.list_edges(namespace).await?;

        Ok(crate::rdf::rows_to_quads(
            &rows, namespace, tier, generation, &edges,
        ))
    }
}

/// Store state a catalog write on a caller-owned connection needs.
///
/// Detached from `&LadybugStore` so it can be moved into the `'static` write
/// closures that own the connection: it carries no connection and takes no
/// write turn.
#[derive(Clone)]
pub(crate) struct OntobugCatalogOnConn {
    pub(super) dirty: Arc<Dirty>,
    pub(super) db: Arc<Database>,
    pub(super) local_path: PathBuf,
}

/// The ontology inputs a refresh reads in one store turn: the registry row id
/// and metadata, plus the three payload sets (action, concept, ontology rows).
pub(super) type OntologyLoad = (
    Option<(String, serde_json::Value)>,
    Vec<(String, MemoryPayload)>,
    Vec<(String, MemoryPayload)>,
    Vec<(String, MemoryPayload)>,
);

/// One managed `SchemaEntry` row as the catalog read surface reports it.
#[derive(Debug, Clone)]
struct StoredCatalogEntry {
    pub(super) graph_iri: String,
    pub(super) sha256: String,
    pub(super) source_kind: String,
    pub(super) source_id: String,
    projector_version: String,
}

/// Shared active-row filter for the ontology index: archived, retired
/// (`valid_to`), mesh-conflicting and reader-restricted rows never load. Sorted callers use the
/// returned `(valid_from, id)` prefix.
pub(super) fn active_index_row(
    id: String,
    payload: MemoryPayload,
    now_ts: i64,
) -> Option<(i64, String, MemoryPayload)> {
    if crate::registry::index_row_is_inactive(&payload.metadata, now_ts) {
        return None;
    }
    // The index serves every caller, so a row only some callers may read
    // (`visible_to`, a non-public `access_policy`) stays out of it.
    if !crate::rdf::taxonomy::is_public_access_policy(&payload.metadata) {
        return None;
    }
    let valid_from = payload
        .metadata
        .get("valid_from")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    Some((valid_from, id, payload))
}

pub(super) fn catalog_column_value(row: &[lbug::Value], index: usize) -> String {
    match row.get(index) {
        Some(value) => {
            let text = format!("{value}");
            if text == "null" {
                String::new()
            } else {
                text
            }
        }
        None => String::new(),
    }
}

/// How many lossless `Statement` rows a managed graph stores. Presence is not
/// enough: a partial or corrupt projection keeps at least one row, so callers
/// compare this exact count with the source's expected projected count.
fn catalog_projection_statement_count(conn: &Connection<'_>, graph_iri: &str) -> Result<usize> {
    if !table_exists_checked(conn, "Statement")? {
        return Ok(0);
    }
    let token = format!("<{graph_iri}>");
    let query = format!(
        "MATCH (a:RdfNode)-[s:Statement]->(b:RdfNode) WHERE s.graph = '{}' RETURN count(*)",
        escape_ladybug_string(&token)
    );
    let mut rows = conn.query(&query)?;
    let Some(row) = rows.next().map(|row| row.row_result()).transpose()? else {
        return Ok(0);
    };
    Ok(catalog_column_value(&row, 0).parse::<usize>().unwrap_or(0))
}

/// The catalog's table names and kinds as one snapshot. Artifact names are
/// preflighted against it before the ledger records them, so a user-owned table
/// can never be claimed, renamed aside, or dropped by recovery.
pub(super) fn catalog_tables(conn: &Connection) -> Result<HashMap<String, bool>> {
    let mut tables = HashMap::new();
    for row in conn.query("CALL show_tables() RETURN *")? {
        let row = row.row_result()?;
        if let (Some(lbug::Value::String(name)), Some(lbug::Value::String(kind))) =
            (row.get(1), row.get(2))
        {
            tables.insert(name.clone(), kind.to_ascii_lowercase().contains("rel"));
        }
    }
    Ok(tables)
}

pub(super) fn graph_name_in_scope(scope: &NamespaceProjectionScope, graph: &GraphName) -> bool {
    match graph {
        GraphName::NamedNode(node) => {
            node.as_str().starts_with(&scope.graph_prefix)
                || node.as_str().starts_with(&scope.embedded_prefix)
        }
        _ => false,
    }
}

/// The authoritative managed sources for one namespace: the shared embedded
/// manifest, the active registry SHACL row, and every active ontology memory
/// row. The registry row is located by its metadata mark (canonical id first)
/// so a relocated row keeps owning its graph. A source that cannot be
/// projected is returned as an error so callers can report `invalid_source`
/// (verify) or fail closed (project).
fn load_authoritative_catalog_sources(
    conn: &Connection<'_>,
    namespace: &str,
) -> Result<Vec<AuthoritativeCatalogSource>> {
    let mut sources: Vec<AuthoritativeCatalogSource> =
        crate::store::ontology_catalog::embedded_manifest()
            .into_iter()
            .map(|(graph, document)| AuthoritativeCatalogSource::shacl(graph, document))
            .collect();
    let now_ts = chrono::Utc::now().timestamp();

    if let Some((registry_id, payload)) = active_registry_row_in_conn(conn, namespace, now_ts)? {
        match crate::store::ontology_catalog::registry_projection_document(
            namespace,
            &registry_id,
            &payload,
        ) {
            Ok(Some((graph, document))) => {
                sources.push(AuthoritativeCatalogSource::shacl(graph, document));
            }
            Ok(None) => {}
            Err(error) => {
                if let Ok(graph) =
                    ManagedOntologyGraphId::registry_with_source(namespace, &registry_id)
                {
                    sources.push(AuthoritativeCatalogSource {
                        graph,
                        document: Err(error.to_string()),
                        role: ontobug::SchemaRole::Shacl,
                        options: ontobug::AddOptions::default(),
                    });
                }
            }
        }
    }

    let query = format!(
        "MATCH (m:Memory) WHERE m.namespace = '{}' AND m.memory_type = '{}' RETURN m.id",
        escape_ladybug_string(namespace),
        escape_ladybug_string(ONTOLOGY_MEMORY_TYPE)
    );
    let rows = conn.query(&query)?;
    let mut ids = Vec::new();
    for row in rows {
        let row = row.row_result()?;
        ids.push(catalog_column_value(&row, 0));
    }
    ids.sort();
    ids.dedup();
    for id in ids {
        let Some(payload) = memory_payload_in_conn(conn, namespace, &id)? else {
            continue;
        };
        if payload.memory_type != ONTOLOGY_MEMORY_TYPE {
            continue;
        }
        let Some((_valid_from, id, payload)) = active_index_row(id, payload, now_ts) else {
            continue;
        };
        match crate::store::ontology_catalog::ontology_projection_document(namespace, &id, &payload)
        {
            Ok(Some((graph, document, metadata))) => {
                sources.push(AuthoritativeCatalogSource {
                    graph,
                    document: Ok(document),
                    role: ontology_projection_role(&metadata),
                    options: ontology_projection_options(&metadata),
                });
            }
            Ok(None) => {}
            Err(error) => {
                if let Ok(graph) = ManagedOntologyGraphId::memory(namespace, &id) {
                    sources.push(AuthoritativeCatalogSource {
                        graph,
                        document: Err(error.to_string()),
                        role: ontobug::SchemaRole::Shacl,
                        options: ontobug::AddOptions::default(),
                    });
                }
            }
        }
    }
    sources.sort_by(|a, b| a.graph.graph_iri().cmp(b.graph.graph_iri()));
    Ok(sources)
}

/// Load one stored ontology row into the in-memory index. Bounds and Turtle
/// syntax are rechecked here because historical rows predate the write gate.
pub(super) fn load_ontology_row_into_index(
    idx: &mut crate::rdf::OntologyIndex,
    row_id: &str,
    payload: &MemoryPayload,
) -> anyhow::Result<()> {
    let metadata = OntologyMetadata::from_metadata(&payload.metadata)?;
    let source = source_bytes(payload);
    check_ontology_source_bounds(source, 0)?;
    let triples = parse_ontology_source(source)?;
    check_ontology_source_bounds(source, triples.len())?;
    match metadata.schema_role {
        OntologySchemaRole::Shacl => {
            idx.merge_shacl_document(&payload.content, row_id)?;
        }
        OntologySchemaRole::Ontology => {
            let mut row_idx = crate::rdf::OntologyIndex::default();
            row_idx.load_ontology_assertions(&triples, row_id);
            idx.overlay_higher_priority(&row_idx, row_id);
        }
    }
    Ok(())
}

/// The authoritative sources a startup reconcile should project for one
/// namespace: the active registry SHACL row and every active ontology memory
/// row.
///
/// Inactive (archived, retired or mesh-conflicting) rows are non-authoritative:
/// their managed graphs are omitted here and therefore become deterministic
/// drop targets. A source that exists but cannot be projected fails the
/// reconcile; it is reported, never destructively dropped.
fn load_reconcile_authoritative_sources(
    conn: &Connection<'_>,
    namespace: &str,
) -> Result<Vec<AuthoritativeCatalogSource>> {
    use crate::store::ontology_catalog as catalog_surface;
    let mut sources = Vec::new();
    let now_ts = chrono::Utc::now().timestamp();

    // The registry row is authoritative like an ontology row: an archived,
    // retired or mesh-conflicting registry owns no projection and its managed
    // graph becomes a drop target. Metadata locates a relocated row's actual
    // id so its destination graph stays authoritative.
    if let Some((registry_id, payload)) = active_registry_row_in_conn(conn, namespace, now_ts)? {
        match catalog_surface::registry_projection_document(namespace, &registry_id, &payload) {
            Ok(Some((graph, document))) => {
                sources.push(AuthoritativeCatalogSource::shacl(graph, document));
            }
            Ok(None) => {}
            Err(error) => anyhow::bail!(
                "cannot reconcile invalid registry SHACL in namespace '{namespace}': {error}"
            ),
        }
    }

    let query = format!(
        "MATCH (m:Memory) WHERE m.namespace = '{}' AND m.memory_type = '{}' RETURN m.id",
        escape_ladybug_string(namespace),
        escape_ladybug_string(ONTOLOGY_MEMORY_TYPE)
    );
    let mut ids = Vec::new();
    for row in conn.query(&query)? {
        let row = row.row_result()?;
        ids.push(catalog_column_value(&row, 0));
    }
    ids.sort();
    ids.dedup();
    for id in ids {
        let Some(payload) = memory_payload_in_conn(conn, namespace, &id)? else {
            continue;
        };
        if payload.memory_type != ONTOLOGY_MEMORY_TYPE {
            continue;
        }
        if active_index_row(id.clone(), payload.clone(), now_ts).is_none() {
            continue;
        }
        match catalog_surface::ontology_projection_document(namespace, &id, &payload) {
            Ok(Some((graph, document, metadata))) => sources.push(AuthoritativeCatalogSource {
                graph,
                document: Ok(document),
                role: ontology_projection_role(&metadata),
                options: ontology_projection_options(&metadata),
            }),
            Ok(None) => {}
            Err(error) => anyhow::bail!(
                "cannot reconcile invalid ontology source '{id}' in namespace '{namespace}': {error}"
            ),
        }
    }
    sources.sort_by(|a, b| a.graph.graph_iri().cmp(b.graph.graph_iri()));
    Ok(sources)
}

pub(super) fn ontology_projection_options(metadata: &OntologyMetadata) -> ontobug::AddOptions {
    ontobug::AddOptions {
        applies_to: metadata
            .applies_to
            .iter()
            .filter_map(|graph| NamedNode::new(graph).ok())
            .map(GraphName::NamedNode)
            .collect(),
        version: metadata.version.clone(),
        imports: metadata
            .imports
            .iter()
            .filter_map(|import| NamedNode::new(import).ok())
            .collect(),
        inactive: false,
    }
}

pub(super) fn ontology_projection_role(metadata: &OntologyMetadata) -> ontobug::SchemaRole {
    match metadata.schema_role {
        crate::store::ontology_catalog::OntologySchemaRole::Ontology => {
            ontobug::SchemaRole::Ontology
        }
        crate::store::ontology_catalog::OntologySchemaRole::Shacl => ontobug::SchemaRole::Shacl,
    }
}

/// Revalidate a stored registry SHACL document before it can mutate the index.
/// The registry row is historical input like an ontology row, so the same byte
/// and triple bounds plus Turtle syntax gate applies.
pub(super) fn prevalidate_registry_shacl(ttl: &str) -> anyhow::Result<()> {
    check_ontology_source_bounds(ttl.as_bytes(), 0)?;
    let triples = parse_ontology_source(ttl.as_bytes())?;
    check_ontology_source_bounds(ttl.as_bytes(), triples.len())?;
    Ok(())
}

/// One scope's deterministic reconcile inside the caller's transaction.
///
/// For every managed graph in scope: skip when source kind, source id,
/// projector version, SHA-256 and projection presence all match; replace
/// otherwise; drop a managed graph whose authoritative source was removed or
/// went inactive. Only managed NeuroStrata graph IRIs owned by this scope are
/// ever considered, so unmanaged graphs survive untouched.
fn reconcile_managed_graphs_in_tx(
    catalog: &ontobug::Catalog,
    conn: &Connection<'_>,
    scope: &NamespaceProjectionScope,
    namespace: &str,
    embedded_only: bool,
) -> Result<()> {
    use crate::store::ontology_catalog as catalog_surface;

    let mut desired: Vec<AuthoritativeCatalogSource> = if embedded_only {
        catalog_surface::embedded_manifest()
            .into_iter()
            .map(|(graph, document)| AuthoritativeCatalogSource::shacl(graph, document))
            .collect()
    } else {
        load_reconcile_authoritative_sources(conn, namespace)?
    };
    desired.sort_by(|a, b| a.graph.graph_iri().cmp(b.graph.graph_iri()));
    // Fail closed on any invalid source before the first mutation: no partial
    // managed set.
    for source in &desired {
        if let Err(error) = &source.document {
            anyhow::bail!("cannot reconcile {}: {error}", source.graph.graph_iri());
        }
    }

    let entries = stored_catalog_entries(conn, catalog)?;
    let owned: Vec<&StoredCatalogEntry> = entries
        .iter()
        .filter(|entry| {
            ManagedOntologyGraphId::parse(&entry.graph_iri).is_some_and(|graph| {
                graph.namespace_key() == scope.namespace_key
                    && if embedded_only {
                        graph.source_kind()
                            == catalog_surface::ManagedOntologySourceKind::EmbeddedShacl
                    } else {
                        graph.source_kind()
                            != catalog_surface::ManagedOntologySourceKind::EmbeddedShacl
                    }
            })
        })
        .collect();
    let stored: HashMap<&str, &StoredCatalogEntry> = owned
        .iter()
        .map(|entry| (entry.graph_iri.as_str(), *entry))
        .collect();

    let mut desired_iris: BTreeSet<&str> = BTreeSet::new();
    for source in &desired {
        let graph_iri = source.graph.graph_iri();
        desired_iris.insert(graph_iri);
        let document = source
            .document
            .as_ref()
            .expect("invalid sources were refused above");
        // The projection is exactly the Statement rows: compare the stored
        // count with the source's expected projected count. A document with
        // no triples legitimately expects zero, so it is healthy, not absent.
        let expected_statements =
            catalog_surface::projected_statement_count(graph_iri, document)
                .map_err(|error| anyhow::anyhow!("cannot reconcile {graph_iri}: {error}"))?;
        let existing = stored.get(graph_iri).copied();
        let stored_statements = match existing {
            None => 0,
            Some(_) => catalog_projection_statement_count(conn, graph_iri)?,
        };
        let matching = existing.is_some_and(|entry| {
            entry.sha256 == catalog_surface::sha256_hex(document)
                && entry.source_kind == source.graph.source_kind().as_str()
                && entry.source_id == source.graph.source_id()
                && entry.projector_version == ontobug::ladybug::PROJECTOR_VERSION
                && stored_statements == expected_statements
        });
        if matching {
            continue;
        }
        if existing.is_some() {
            drop_managed_ontology_graph_on_conn(catalog, conn, scope, &source.graph)?;
        }
        add_managed_ontology_graph_on_conn(
            catalog,
            conn,
            scope,
            &source.graph,
            document,
            source.role,
            &source.options,
        )?;
    }

    for entry in &owned {
        if desired_iris.contains(entry.graph_iri.as_str()) {
            continue;
        }
        let Some(graph) = ManagedOntologyGraphId::parse(&entry.graph_iri) else {
            continue;
        };
        drop_managed_ontology_graph_on_conn(catalog, conn, scope, &graph)?;
    }
    Ok(())
}

/// Every registered graph with its stored provenance, in graph order. The
/// registrations come from the schema catalog itself (a read, never DDL); the
/// provenance columns are the store-owned fields stamped beside them.
fn stored_catalog_entries(
    conn: &Connection<'_>,
    catalog: &ontobug::Catalog,
) -> Result<Vec<StoredCatalogEntry>> {
    let registered = catalog.list_on(conn)?;
    let mut metadata: HashMap<String, (String, String, String)> = HashMap::new();
    let rows = conn.query(
        "MATCH (e:SchemaEntry) RETURN e.graph, e.sourceKind, e.sourceId, e.projectorVersion",
    )?;
    for row in rows {
        let row = row.row_result()?;
        metadata.insert(
            catalog_column_value(&row, 0),
            (
                catalog_column_value(&row, 1),
                catalog_column_value(&row, 2),
                catalog_column_value(&row, 3),
            ),
        );
    }
    let mut entries = Vec::new();
    for entry in registered {
        let graph_iri = match entry.graph {
            GraphName::NamedNode(node) => node.as_str().to_string(),
            _ => continue,
        };
        let (source_kind, source_id, projector_version) =
            metadata.remove(&graph_iri).unwrap_or_default();
        entries.push(StoredCatalogEntry {
            graph_iri,
            sha256: entry.sha256.unwrap_or_default(),
            source_kind,
            source_id,
            projector_version,
        });
    }
    entries.sort_by(|a, b| a.graph_iri.cmp(&b.graph_iri));
    Ok(entries)
}

/// Drop one managed graph inside the caller's transaction. The test fault is
/// checked after the drop so a rollback must restore the projection too.
pub(super) fn drop_managed_ontology_graph_on_conn(
    catalog: &ontobug::Catalog,
    conn: &Connection<'_>,
    scope: &NamespaceProjectionScope,
    graph: &ManagedOntologyGraphId,
) -> ontobug::Result<()> {
    let named = NamedNode::new(graph.graph_iri())?;
    catalog.drop_graph_on(conn, GraphNameRef::NamedNode(named.as_ref()), scope)?;
    if fault_injected!(OntologyProjectionDrop) {
        return Err(ontobug::Error::Other(
            "injected ontology projection drop failure".to_string(),
        ));
    }
    Ok(())
}

/// Add one managed graph inside the caller's transaction. The test fault is
/// checked after the add so a rollback must restore the source and remove the
/// destination projection.
pub(super) fn add_managed_ontology_graph_on_conn(
    catalog: &ontobug::Catalog,
    conn: &Connection<'_>,
    scope: &NamespaceProjectionScope,
    graph: &ManagedOntologyGraphId,
    document: &[u8],
    role: ontobug::SchemaRole,
    options: &ontobug::AddOptions,
) -> ontobug::Result<()> {
    let named = NamedNode::new(graph.graph_iri())?;
    catalog.add_on(
        conn,
        ontobug::AddOnRequest {
            role,
            graph: GraphNameRef::NamedNode(named.as_ref()),
            document,
            format: ontobug::oxigraph::io::RdfFormat::Turtle,
            options,
            scope,
        },
    )?;
    #[cfg(test)]
    managed_projection_probe::record(&scope.namespace_key, graph.graph_iri());
    // ontobug's registration writes empty provenance defaults. The store owns
    // the source identity (§6.2), so it stamps the columns here, inside the
    // same transaction as the registration it describes.
    let provenance = format!(
        "MATCH (e:SchemaEntry) WHERE e.graph = '{}' SET e.sourceKind = '{}', e.sourceId = '{}', e.projectorVersion = '{}'",
        escape_ladybug_string(graph.graph_iri()),
        escape_ladybug_string(graph.source_kind().as_str()),
        escape_ladybug_string(graph.source_id()),
        ontobug::ladybug::PROJECTOR_VERSION,
    );
    conn.query(&provenance)
        .map_err(|error| ontobug::Error::Other(format!("stamp SchemaEntry provenance: {error}")))?;
    if fault_injected!(OntologyProjectionSync) {
        return Err(ontobug::Error::Other(
            "injected ontology projection sync failure".to_string(),
        ));
    }
    Ok(())
}

/// Refuse to remove `target` while another active ontology in the same scope
/// imports it, by graph name or ontology IRI. The check is deliberately before
/// the drop: a refused mutation leaves rows and projections untouched.
pub(super) fn ensure_no_dependent_managed_imports_on_conn(
    catalog: &ontobug::Catalog,
    conn: &Connection<'_>,
    scope: &NamespaceProjectionScope,
    target: &ManagedOntologyGraphId,
    extra_identities: &[String],
) -> ontobug::Result<()> {
    let entries = catalog.list_on(conn)?;
    let target_token = format!("<{}>", target.graph_iri());
    let mut identities: BTreeSet<String> = extra_identities.iter().cloned().collect();
    identities.insert(target.graph_iri().to_string());
    if let Some(entry) = entries
        .iter()
        .find(|entry| entry.graph.to_string() == target_token)
    {
        if let Some(iri) = &entry.iri {
            identities.insert(iri.as_str().to_string());
        }
    }
    let rdf_type = format!("<{}>", ontobug::registry::RDF_TYPE);
    let owl_ontology = format!("<{}>", ontobug::registry::owl::ONTOLOGY);
    let owl_imports = format!("<{}>", ontobug::registry::owl::IMPORTS);
    for triple in catalog.read_triples_on(conn, &target_token, scope)? {
        if triple.predicate == rdf_type && triple.object == owl_ontology {
            identities.insert(strip_iri_token(&triple.subject).to_string());
        }
    }

    let mut dependents = BTreeSet::new();
    for entry in entries
        .iter()
        .filter(|entry| entry.active && entry.role == ontobug::SchemaRole::Ontology)
    {
        if entry.graph.to_string() == target_token || !graph_name_in_scope(scope, &entry.graph) {
            continue;
        }
        let mut imports: BTreeSet<String> = entry
            .imports
            .iter()
            .map(|import| import.as_str().to_string())
            .collect();
        for triple in catalog.read_triples_on(conn, &entry.graph.to_string(), scope)? {
            if triple.predicate == owl_imports {
                imports.insert(strip_iri_token(&triple.object).to_string());
            }
        }
        if imports.iter().any(|import| identities.contains(import)) {
            dependents.insert(entry.graph.to_string());
        }
    }
    if dependents.is_empty() {
        return Ok(());
    }
    Err(ontobug::Error::Other(format!(
        "cannot remove ontology graph <{}>: still imported by active ontology graph(s) {}",
        target.graph_iri(),
        dependents.into_iter().collect::<Vec<_>>().join(", ")
    )))
}
