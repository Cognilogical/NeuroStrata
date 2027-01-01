//! The schema registry in Ladybug: one `SchemaEntry` node per registration.
//!
//! This is the store of record for which named graphs hold ontologies, SHACL shapes or
//! ShEx schemas and which data graphs each one governs. There is no RDF registry graph
//! and no SPARQL involved: every operation below is parameterised Cypher through the
//! `lbug` crate's Rust API (`Connection::prepare` plus `Connection::execute` for writes,
//! `Connection::query` for reads), so graph IRIs never touch a query string.
//!
//! ```no_run
//! use ontobug::{Catalog, LadybugSchemaStore};
//!
//! let catalog = Catalog::open("dataset.trig", "dataset.lbdb")?;
//! assert_eq!(catalog.list()?.len(), catalog.registry().load_entries()?.len());
//! # Ok::<_, Box<dyn std::error::Error>>(())
//! ```

use crate::error::{Error, Result};
use crate::registry::{RDF_TYPE, SchemaGraph, SchemaRole};
use lbug::{Connection, Database, LogicalType, SystemConfig, Value};
use oxrdf::{GraphName, GraphNameRef, NamedNode};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;

/// The default graph as stored in Ladybug (a plain label round-trips losslessly, while an
/// IRI for it would be ambiguous with a real named graph).
const DEFAULT_LABEL: &str = "DEFAULT";

/// A Ladybug-backed schema registry: one `SchemaEntry` node per registration.
///
/// The store shares ownership of the Ladybug [`Database`] through an [`Arc`], so it — and
/// the [`Catalog`](crate::Catalog) holding it — stays [`Clone`]. A fresh [`Connection`]
/// is opened per operation, which keeps the type free of the connection's borrow of the
/// database.
#[derive(Clone)]
pub struct LadybugSchemaStore {
    db: Arc<Database>,
    path: PathBuf,
}

/// The Cypher schema of the registry. Lists are JSON arrays in `STRING` properties so one
/// node holds a whole registration without relationship tables.
const CREATE_TABLE: &str = "CREATE NODE TABLE SchemaEntry(\
    id STRING PRIMARY KEY, \
    graph STRING, \
    role STRING, \
    ontologyIri STRING, \
    version STRING, \
    sha256 STRING, \
    active BOOLEAN, \
    loadedAt STRING, \
    appliesTo STRING, \
    imports STRING, \
    sourceKind STRING, \
    sourceId STRING, \
    projectorVersion STRING)";

/// Managed-source metadata columns added to `SchemaEntry` after its first release.
/// Older databases gain them through [`LadybugSchemaStore::ensure_table_on`].
const SCHEMA_ENTRY_SOURCE_COLUMNS: [(&str, &str); 3] = [
    ("sourceKind", "STRING"),
    ("sourceId", "STRING"),
    ("projectorVersion", "STRING"),
];

/// Node and relationship tables for projected schema content: the schemas themselves as
/// a property graph (see [`LadybugSchemaStore::project_ontology`]), plus the lossless
/// triple store underneath it all (see [`LadybugSchemaStore::insert_triples`]).
const CONTENT_TABLES: [&str; 15] = [
    "CREATE NODE TABLE OntologyClass(\
        id STRING PRIMARY KEY, iri STRING, label STRING, comment STRING, namespace STRING, graph STRING)",
    "CREATE NODE TABLE OntologyProperty(\
        id STRING PRIMARY KEY, iri STRING, kind STRING, label STRING, comment STRING, \
        rangeDatatypes STRING, namespace STRING, graph STRING)",
    "CREATE NODE TABLE ShaclShape(\
        id STRING PRIMARY KEY, shape STRING, targetClasses STRING, targetNodes STRING, \
        targetSubjectsOf STRING, targetObjectsOf STRING, message STRING, severity STRING, \
        deactivated BOOLEAN, namespace STRING, graph STRING)",
    "CREATE NODE TABLE ShaclProperty(\
        id STRING PRIMARY KEY, shapeId STRING, path STRING, datatype STRING, class STRING, \
        nodeKind STRING, minCount INT64, maxCount INT64, pattern STRING, \
        minInclusive STRING, maxInclusive STRING, message STRING, severity STRING, \
        deactivated BOOLEAN, namespace STRING, graph STRING)",
    "CREATE REL TABLE SUBCLASS_OF(FROM OntologyClass TO OntologyClass)",
    "CREATE REL TABLE EQUIVALENT_CLASS(FROM OntologyClass TO OntologyClass)",
    "CREATE REL TABLE DOMAIN(FROM OntologyProperty TO OntologyClass)",
    "CREATE REL TABLE RANGE(FROM OntologyProperty TO OntologyClass)",
    "CREATE REL TABLE HAS_CONSTRAINT(FROM ShaclShape TO ShaclProperty)",
    "CREATE REL TABLE TARGETS(FROM ShaclShape TO OntologyClass)",
    "CREATE REL TABLE ON_PROPERTY(FROM ShaclProperty TO OntologyProperty)",
    "CREATE NODE TABLE Namespace(\
        iri STRING PRIMARY KEY, prefix STRING, sourceGraphs STRING, termCount INT64, triples INT64)",
    "CREATE NODE TABLE ManagedNamespace(\
        id STRING PRIMARY KEY, namespaceScope STRING, iri STRING, prefix STRING, \
        sourceGraphs STRING, termCount INT64, triples INT64)",
    "CREATE NODE TABLE RdfNode(\
        id STRING PRIMARY KEY, kind STRING, value STRING, datatype STRING, lang STRING, namespace STRING)",
    "CREATE REL TABLE Statement(\
        FROM RdfNode TO RdfNode, predicate STRING, graph STRING, namespace STRING, ord INT64)",
];

/// Content relationship tables with their endpoint node tables.
// RDF predicates read while projecting schema content.
const RDFS_CLASS: &str = "http://www.w3.org/2000/01/rdf-schema#Class";
const RDFS_LABEL: &str = "http://www.w3.org/2000/01/rdf-schema#label";
const RDFS_COMMENT: &str = "http://www.w3.org/2000/01/rdf-schema#comment";
const RDFS_DOMAIN: &str = "http://www.w3.org/2000/01/rdf-schema#domain";
const RDFS_RANGE: &str = "http://www.w3.org/2000/01/rdf-schema#range";
const RDF_PROPERTY: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#Property";
const OWL_CLASS: &str = "http://www.w3.org/2002/07/owl#Class";
const OWL_OBJECT_PROPERTY: &str = "http://www.w3.org/2002/07/owl#ObjectProperty";
const OWL_DATATYPE_PROPERTY: &str = "http://www.w3.org/2002/07/owl#DatatypeProperty";
const OWL_ANNOTATION_PROPERTY: &str = "http://www.w3.org/2002/07/owl#AnnotationProperty";
const OWL_EQUIVALENT_CLASS: &str = "http://www.w3.org/2002/07/owl#equivalentClass";
const OWL_SUBCLASS_OF: &str = "http://www.w3.org/2000/01/rdf-schema#subClassOf";
const SDO_DOMAIN_INCLUDES: &str = "http://schema.org/domainIncludes";
const SDO_RANGE_INCLUDES: &str = "http://schema.org/rangeIncludes";
const XSD_NS: &str = "http://www.w3.org/2001/XMLSchema#";
const SH_NS: &str = "http://www.w3.org/ns/shacl#";

fn sh(local: &str) -> String {
    format!("{SH_NS}{local}")
}

/// An RDF namespace as a Ladybug subgraph: the naming scope shared by terms, kept as one
/// connected graph (RDF namespaces partition names, not data, so cross-namespace edges
/// stay traversable). Every content node carries its `namespace`; `Namespace` nodes are
/// the inventory, maintained by [`LadybugSchemaStore::refresh_namespaces`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamespaceInfo {
    /// The namespace IRI (`http://schema.org/`), i.e. the term IRIs up to and including
    /// their last `#` or `/`.
    pub iri: String,
    /// Short prefix, harvested from `@prefix` declarations or derived from the IRI.
    pub prefix: String,
    /// RDF named graphs whose terms fall in this namespace.
    pub graphs: Vec<String>,
    /// Projected content nodes in this namespace.
    pub terms: usize,
    /// Triple rows whose subject falls in this namespace.
    pub triples: usize,
}

/// The projector version stamped on managed `SchemaEntry` rows (spec §6.2).
pub const PROJECTOR_VERSION: &str = "ns-ontobug-catalog-v1";

/// The managed-graph scope of one NeuroStrata namespace (spec §6.3): every graph a
/// projection reads or writes for it lives under [`Self::graph_prefix`], plus the
/// shared embedded prefix every namespace sees.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamespaceProjectionScope {
    /// The namespace, RFC3986 percent-encoded ([`encode_namespace`]).
    pub namespace_key: String,
    /// `urn:neurostrata:ontology:{namespace_key}:`
    pub graph_prefix: String,
    /// `urn:neurostrata:ontology:_embedded:` (shared, read-only).
    pub embedded_prefix: String,
}

impl NamespaceProjectionScope {
    pub const EMBEDDED_PREFIX: &str = "urn:neurostrata:ontology:_embedded:";
    pub const GRAPH_PREFIX: &str = "urn:neurostrata:ontology:";

    /// The scope of `namespace`; callers validate the namespace itself.
    pub fn new(namespace: &str) -> Self {
        let namespace_key = encode_namespace(namespace);
        let graph_prefix = format!("{}{}:", Self::GRAPH_PREFIX, namespace_key);
        Self {
            namespace_key,
            graph_prefix,
            embedded_prefix: Self::EMBEDDED_PREFIX.to_owned(),
        }
    }

    /// Derive scope from a managed graph name. For non-managed graphs, returns a scope
    /// that only matches that exact graph token (no namespace-wide authority).
    pub fn for_graph(graph: GraphNameRef<'_>) -> Self {
        let token = graph_token(graph);
        let g = bare_iri(&token);
        if g.starts_with(Self::EMBEDDED_PREFIX) {
            return Self::new("_embedded");
        }
        if let Some(rest) = g.strip_prefix(Self::GRAPH_PREFIX)
            && let Some((ns, _)) = rest.split_once(':')
        {
            // ns is already the encoded namespace key from the graph IRI.
            return Self {
                namespace_key: ns.to_owned(),
                graph_prefix: format!("{}{}:", Self::GRAPH_PREFIX, ns),
                embedded_prefix: Self::EMBEDDED_PREFIX.to_owned(),
            };
        }
        Self::new(&format!("__graph__:{g}"))
    }
}

/// RFC3986 percent-encoding of a namespace's UTF-8 bytes for managed graph IRIs:
/// unreserved characters stay, everything else (`/`, `%`, …) becomes uppercase `%XX`.
pub fn encode_namespace(namespace: &str) -> String {
    let mut out = String::with_capacity(namespace.len());
    for byte in namespace.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// Source provenance stored on a managed `SchemaEntry` row (spec §6.2). `None` means
/// the row predates the metadata columns (or carries no managed source): the legacy
/// default, read back from the columns' empty/NULL values.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SchemaEntryMetadata {
    /// `embedded_shacl`, `registry_shacl` or `ontology_memory`.
    pub source_kind: Option<String>,
    /// Embedded document name, registry row id or ontology memory id.
    pub source_id: Option<String>,
    /// The projector that wrote the row ([`PROJECTOR_VERSION`]).
    pub projector_version: Option<String>,
}

/// One RDF triple as stored losslessly in Ladybug: subject/predicate/object are
/// N-Triples tokens (`<iri>`, `_:label`, `"lex"^^<dt>`, `"lex"@lang`), so rows
/// concatenate back to byte-exact N-Triples; `lex` is the unescaped literal value
/// ("" for non-literals); `graph` is a graph token (see [`graph_token`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TripleRow {
    pub graph: String,
    pub subject: String,
    pub predicate: String,
    pub object: String,
    pub lex: String,
    pub namespace: String,
}

/// A graph name as stored in triple rows: the N-Triples token for named (`<iri>`) and
/// blank (`_:label`) graphs, `DEFAULT` for the default graph.
pub(crate) fn graph_token(graph: GraphNameRef<'_>) -> String {
    match graph {
        GraphNameRef::NamedNode(n) => n.to_string(),
        GraphNameRef::DefaultGraph => DEFAULT_LABEL.to_owned(),
        GraphNameRef::BlankNode(b) => b.to_string(),
    }
}

/// The namespace of a term IRI: up to and including its last `#`, `/` or `:` past the
/// scheme ("" for blank labels and bare hosts).
fn namespace_of(iri: &str) -> String {
    if iri.starts_with("_:") {
        return String::new();
    }
    match iri.rfind(['#', '/', ':']) {
        Some(i) if i >= 8 => iri[..i + 1].to_owned(),
        _ => String::new(),
    }
}

/// A term IRI without `<…>`, `^` path markers or blank-node prefixes, for namespace
/// computation over stored display forms.
fn bare_iri(s: &str) -> &str {
    s.strip_prefix('^').unwrap_or(s).trim_matches(['<', '>'])
}

fn storage_scope_for_graph(scope: &NamespaceProjectionScope, graph_label: &str) -> String {
    let g = bare_iri(graph_label);
    if g.starts_with(NamespaceProjectionScope::EMBEDDED_PREFIX) {
        "_embedded".to_owned()
    } else {
        scope.namespace_key.clone()
    }
}

pub(crate) fn graph_in_scope(scope: &NamespaceProjectionScope, graph: &str) -> bool {
    let g = bare_iri(graph);
    if g.starts_with(scope.embedded_prefix.as_str()) || g.starts_with(scope.graph_prefix.as_str()) {
        return true;
    }
    if let Some(target) = scope.namespace_key.strip_prefix("__graph__:") {
        return g == target;
    }
    false
}

fn managed_content_id(scope: &NamespaceProjectionScope, graph_label: &str, iri: &str) -> String {
    let ss = storage_scope_for_graph(scope, graph_label);
    format!("{ss}\x1f{graph_label}\x1f{iri}")
}

fn strip_managed_content_id(id: &str) -> String {
    let mut parts = id.splitn(3, '\x1f');
    let first = parts.next().unwrap_or("");
    let second = parts.next();
    let third = parts.next();
    match (second, third) {
        (Some(glabel), Some(iri)) if !first.is_empty() => format!("{glabel}\x1f{iri}"),
        _ => id.to_owned(),
    }
}

fn managed_blank_node_id(
    scope: &NamespaceProjectionScope,
    graph_token: &str,
    blank_label: &str,
) -> String {
    let ss = storage_scope_for_graph(scope, graph_token);
    format!("{ss}\x1f{graph_token}\x1f_:{blank_label}")
}

fn strip_managed_rdf_node_id(id: &str) -> String {
    if let Some(pos) = id.rfind("\x1f_:") {
        return id[pos + 1..].to_owned();
    }
    id.to_owned()
}

fn managed_namespace_row_id(scope: &NamespaceProjectionScope, iri: &str) -> String {
    format!("{}\x1f{}", scope.namespace_key, iri)
}

fn content_id_in_scope(scope: &NamespaceProjectionScope, id: &str) -> bool {
    let mut parts = id.splitn(3, '\x1f');
    let first = parts.next().unwrap_or("");
    let second = parts.next();
    let third = parts.next();
    if second.is_some() && third.is_some() {
        return first == "_embedded" || first == scope.namespace_key;
    }
    false
}

fn resolve_node_scoped(
    pool: &std::collections::BTreeSet<String>,
    scope: &NamespaceProjectionScope,
    glabel: &str,
    iri: &str,
) -> Option<String> {
    let own = managed_content_id(scope, glabel, iri);
    if pool.contains(&own) {
        return Some(own);
    }
    // No fallback outside projection scope. Embedded-scope ids are in-scope by design.
    pool.iter()
        .find(|id| strip_managed_content_id(id).ends_with(&format!("\x1f{iri}")))
        .cloned()
}

fn resolve_property_scoped(
    pool: &std::collections::BTreeSet<String>,
    scope: &NamespaceProjectionScope,
    glabel: &str,
    iri: &str,
) -> Option<String> {
    resolve_node_scoped(pool, scope, glabel, iri)
}

fn sanitize_prefix(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect::<String>()
        .to_ascii_lowercase()
}

/// A short prefix for a namespace IRI: the last path segment (`…/hr#` → `hr`), else the
/// host's first label (`http://schema.org/` → `schema`), suffixed on collision.
fn auto_prefix(iri: &str, taken: &mut std::collections::BTreeSet<String>) -> String {
    let no_scheme = iri.split("://").nth(1).unwrap_or(iri);
    let mut base = String::new();
    let trimmed = no_scheme.trim_end_matches(['#', '/']);
    if (trimmed.contains('/') || trimmed.contains('#'))
        && let Some(seg) = trimmed.rsplit(['#', '/']).next()
    {
        base = sanitize_prefix(seg);
    }
    if base.is_empty() {
        let host = no_scheme.split('/').next().unwrap_or("");
        let host = host.strip_prefix("www.").unwrap_or(host);
        base = sanitize_prefix(host.split('.').next().unwrap_or(""));
    }
    if base.is_empty() || !base.starts_with(|c: char| c.is_ascii_alphabetic()) {
        base = format!("ns{base}");
    }
    let mut i = 0;
    loop {
        let cand = if i == 0 {
            base.clone()
        } else {
            format!("{base}{i}")
        };
        if taken.insert(cand.clone()) {
            return cand;
        }
        i += 1;
    }
}

/// What projecting one graph's content built (see
/// [`Catalog::project_graph_content`](crate::Catalog::project_graph_content)).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Projected {
    pub classes: usize,
    pub properties: usize,
    /// `SUBCLASS_OF`, `EQUIVALENT_CLASS`, `DOMAIN` and `RANGE` edges.
    pub edges: usize,
    pub shapes: usize,
    pub constraints: usize,
    /// `TARGETS` plus `ON_PROPERTY` links into the ontology, rebuilt over all shapes.
    pub links: usize,
    /// Namespaces present after the refresh.
    pub namespaces: usize,
}

impl LadybugSchemaStore {
    /// Opens (creating when missing) the Ladybug database at `path` and ensures the
    /// `SchemaEntry` table exists. `path` is a `.lbdb` path, e.g. `"dataset.lbdb"`.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let db = Arc::new(
            Database::new(path.clone(), SystemConfig::default())
                .map_err(|e| Error::Ladybug(e.to_string()))?,
        );
        let store = Self { db, path };
        store.ensure_table()?;
        Ok(store)
    }

    /// An in-memory registry. Nothing is written to disk; all entries vanish with the process.
    pub fn open_in_memory() -> Result<Self> {
        let db = Arc::new(
            Database::new(":memory:", SystemConfig::default())
                .map_err(|e| Error::Ladybug(e.to_string()))?,
        );
        let store = Self {
            db,
            path: PathBuf::from(":memory:"),
        };
        store.ensure_table()?;
        Ok(store)
    }

    /// Where this registry is persisted (`:memory:` for [`Self::open_in_memory`]).
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Opens an existing Ladybug database at `path` and ensures the `SchemaEntry` table
    /// exists. Unlike [`Self::open`], the database is not created from scratch: `path`
    /// must already exist, and any missing tables are created in place.
    pub fn from_database(
        db: std::sync::Arc<lbug::Database>,
        path: impl AsRef<Path>,
    ) -> Result<Self> {
        let store = Self::from_database_uninitialized(db, path);
        store.ensure_table()?;
        Ok(store)
    }

    /// A registry sharing an existing `Arc<Database>` without touching the database.
    /// [`Self::ensure_table`] creates the tables on demand; callers that already
    /// know the tables exist (or are seeding a fresh database) skip it.
    pub fn from_database_uninitialized(
        db: std::sync::Arc<lbug::Database>,
        path: impl AsRef<Path>,
    ) -> Self {
        Self {
            db,
            path: path.as_ref().to_path_buf(),
        }
    }

    fn connection(&self) -> Result<Connection<'_>> {
        Connection::new(&self.db).map_err(|e| Error::Ladybug(e.to_string()))
    }

    pub fn ensure_table(&self) -> Result<()> {
        let conn = self.connection()?;
        self.ensure_table_on(&conn)?;
        self.backfill_namespaces()?;
        self.refresh_namespaces()?;
        Ok(())
    }

    /// Creates missing registry/content tables and adds columns introduced after a
    /// database was written, on a caller-supplied connection. Idempotent and DDL-only:
    /// safe in a dedicated write turn before reconcile/project, and it never starts,
    /// commits or rolls back a transaction.
    pub fn ensure_table_on(&self, conn: &Connection<'_>) -> Result<()> {
        // `IF NOT EXISTS` keeps re-opens idempotent across lbug versions that accept it;
        // otherwise fall back to a plain CREATE and ignore "already exists".
        let mut ddls = vec![CREATE_TABLE.to_string()];
        ddls.extend(CONTENT_TABLES.iter().map(|s| s.to_string()));
        for ddl in &ddls {
            Self::create_ignoring_exists(conn, ddl)?;
        }
        // Databases written before a column existed gain it here: probe first so a
        // repeated call issues no ALTER at all, and `ADD` NULL-fills existing rows.
        let present = Self::table_columns(conn, "SchemaEntry")?;
        for (column, dtype) in SCHEMA_ENTRY_SOURCE_COLUMNS {
            if !present.contains(column) {
                conn.query(&format!("ALTER TABLE SchemaEntry ADD {column} {dtype}"))
                    .map_err(|e| Error::Ladybug(e.to_string()))?;
            }
        }
        for (table, column, dtype) in [
            ("OntologyClass", "namespace", "STRING"),
            ("OntologyProperty", "namespace", "STRING"),
            ("ShaclShape", "namespace", "STRING"),
            ("ShaclProperty", "namespace", "STRING"),
            ("Namespace", "triples", "INT64"),
        ] {
            conn.query(&format!(
                "ALTER TABLE {table} ADD IF NOT EXISTS {column} {dtype}"
            ))
            .map_err(|e| Error::Ladybug(e.to_string()))?;
        }
        Ok(())
    }

    /// The column names `CALL table_info` reports for `table`.
    fn table_columns(conn: &Connection<'_>, table: &str) -> Result<BTreeSet<String>> {
        let mut out = BTreeSet::new();
        for row in conn
            .query(&format!("CALL table_info('{table}') RETURN *"))
            .map_err(|e| Error::Ladybug(e.to_string()))?
        {
            let row = row.row_result().map_err(Error::Ladybug)?;
            if let Some(Value::String(name)) = row.get(1) {
                out.insert(name.clone());
            }
        }
        Ok(out)
    }

    fn create_ignoring_exists(conn: &Connection<'_>, ddl: &str) -> Result<()> {
        let if_not_exists = ddl.replacen("TABLE ", "TABLE IF NOT EXISTS ", 1);
        if conn.query(&if_not_exists).is_err() {
            match conn.query(ddl) {
                Ok(_) => {}
                Err(e) => {
                    let msg = e.to_string();
                    if !msg.contains("already exists") && !msg.contains("Exists") {
                        return Err(Error::Ladybug(msg));
                    }
                }
            }
        }
        Ok(())
    }

    /// Runs Cypher against the registry and returns the rows, each value through its
    /// display form. This is the query surface that replaces SPARQL: the registry is a
    /// property graph, so it speaks Cypher, e.g.
    /// `MATCH (e:SchemaEntry) WHERE e.role = 'ontology' RETURN e.graph`.
    pub fn cypher(&self, cypher: &str) -> Result<Vec<Vec<String>>> {
        let conn = self.connection()?;
        let result = conn
            .query(cypher)
            .map_err(|e| Error::Ladybug(e.to_string()))?;
        collect_string_rows(result)
    }

    /// Saves `entries`, replacing any previous node with the same graph and role.
    pub fn save_entries(&self, entries: &[SchemaGraph]) -> Result<()> {
        for e in entries {
            self.upsert(e)?;
        }
        Ok(())
    }

    /// Registers a graph, replacing any previous registration of it in the same role.
    pub fn upsert(&self, entry: &SchemaGraph) -> Result<()> {
        self.upsert_with_metadata(entry, &SchemaEntryMetadata::default())
    }

    /// Registers a graph with its managed-source provenance, replacing any previous
    /// registration of it in the same role.
    pub fn upsert_with_metadata(
        &self,
        entry: &SchemaGraph,
        metadata: &SchemaEntryMetadata,
    ) -> Result<()> {
        let conn = self.connection()?;
        let id = entry_id(&entry.graph, entry.role);
        // Delete-then-create: portable across Ladybug versions without relying on MERGE.
        let mut del = conn
            .prepare("MATCH (e:SchemaEntry) WHERE e.id = $id DETACH DELETE e")
            .map_err(|e| Error::Ladybug(e.to_string()))?;
        conn.execute(&mut del, vec![("id", Value::String(id.clone()))])
            .map_err(|e| Error::Ladybug(e.to_string()))?;
        let mut create = conn
            .prepare(
                "CREATE (:SchemaEntry {id: $id, graph: $graph, role: $role, \
                 ontologyIri: $ontologyIri, version: $version, sha256: $sha256, \
                 active: $active, loadedAt: $loadedAt, appliesTo: $appliesTo, imports: $imports, \
                 sourceKind: $sourceKind, sourceId: $sourceId, projectorVersion: $projectorVersion})",
            )
            .map_err(|e| Error::Ladybug(e.to_string()))?;
        conn.execute(
            &mut create,
            vec![
                ("id", Value::String(id)),
                ("graph", Value::String(graph_label(&entry.graph))),
                ("role", Value::String(entry.role.name().to_owned())),
                (
                    "ontologyIri",
                    Value::String(
                        entry
                            .iri
                            .as_ref()
                            .map(|i| i.as_str().to_owned())
                            .unwrap_or_default(),
                    ),
                ),
                (
                    "version",
                    Value::String(entry.version.clone().unwrap_or_default()),
                ),
                (
                    "sha256",
                    Value::String(entry.sha256.clone().unwrap_or_default()),
                ),
                ("active", Value::Bool(entry.active)),
                (
                    "loadedAt",
                    Value::String(entry.loaded_at.clone().unwrap_or_default()),
                ),
                (
                    "appliesTo",
                    Value::String(serde_json::to_string(
                        &entry.applies_to.iter().map(graph_label).collect::<Vec<_>>(),
                    )?),
                ),
                (
                    "imports",
                    Value::String(serde_json::to_string(
                        &entry
                            .imports
                            .iter()
                            .map(|i| i.as_str().to_owned())
                            .collect::<Vec<_>>(),
                    )?),
                ),
                (
                    "sourceKind",
                    Value::String(metadata.source_kind.clone().unwrap_or_default()),
                ),
                (
                    "sourceId",
                    Value::String(metadata.source_id.clone().unwrap_or_default()),
                ),
                (
                    "projectorVersion",
                    Value::String(metadata.projector_version.clone().unwrap_or_default()),
                ),
            ],
        )
        .map_err(|e| Error::Ladybug(e.to_string()))?;
        Ok(())
    }

    /// Removes the registrations of `graph` in every role.
    pub fn remove_graph(&self, graph: &GraphName) -> Result<()> {
        let conn = self.connection()?;
        let mut stmt = conn
            .prepare("MATCH (e:SchemaEntry) WHERE e.graph = $graph DETACH DELETE e")
            .map_err(|e| Error::Ladybug(e.to_string()))?;
        conn.execute(
            &mut stmt,
            vec![("graph", Value::String(graph_label(graph)))],
        )
        .map_err(|e| Error::Ladybug(e.to_string()))?;
        Ok(())
    }

    /// Deletes every registration node.
    pub fn clear(&self) -> Result<()> {
        let conn = self.connection()?;
        conn.query("MATCH (e:SchemaEntry) DETACH DELETE e")
            .map_err(|e| Error::Ladybug(e.to_string()))?;
        Ok(())
    }

    /// Every registration, ordered by role then graph, like
    /// [`Catalog::list`](crate::Catalog::list).
    pub fn load_entries(&self) -> Result<Vec<SchemaGraph>> {
        Ok(self
            .load_entries_with_metadata()?
            .into_iter()
            .map(|(entry, _)| entry)
            .collect())
    }

    /// Every registration with its managed-source provenance, in the same order as
    /// [`Self::load_entries`]. Rows written before the metadata columns existed read
    /// [`SchemaEntryMetadata::default`].
    pub fn load_entries_with_metadata(&self) -> Result<Vec<(SchemaGraph, SchemaEntryMetadata)>> {
        let conn = self.connection()?;
        self.load_entries_with_metadata_on(&conn)
    }

    pub(crate) fn load_entries_with_metadata_on(
        &self,
        conn: &Connection<'_>,
    ) -> Result<Vec<(SchemaGraph, SchemaEntryMetadata)>> {
        let result = conn
            .query(
                "MATCH (e:SchemaEntry) RETURN e.graph, e.role, e.ontologyIri, e.version, \
                 e.sha256, e.active, e.loadedAt, e.appliesTo, e.imports, \
                 e.sourceKind, e.sourceId, e.projectorVersion",
            )
            .map_err(|e| Error::Ladybug(e.to_string()))?;
        let mut out = Vec::new();
        for row in result {
            let row = row.row_result().map_err(Error::Ladybug)?;
            let g = value_string(&row, 0)?;
            let r = value_string(&row, 1)?;
            let role = SchemaRole::from_str(&r)?;
            let graph = if g == DEFAULT_LABEL {
                GraphName::DefaultGraph
            } else {
                GraphName::NamedNode(NamedNode::new(&g)?)
            };
            let mut e = SchemaGraph::new(graph, role);
            let iri = value_string(&row, 2)?;
            if !iri.is_empty() {
                e.iri = Some(NamedNode::new(&iri)?);
            }
            let version = value_string(&row, 3)?;
            if !version.is_empty() {
                e.version = Some(version);
            }
            let sha256 = value_string(&row, 4)?;
            if !sha256.is_empty() {
                e.sha256 = Some(sha256);
            }
            e.active = value_bool(&row, 5)?;
            let loaded = value_string(&row, 6)?;
            if !loaded.is_empty() {
                e.loaded_at = Some(loaded);
            }
            let applies: Vec<String> = serde_json::from_str(&value_string(&row, 7)?)?;
            e.applies_to = applies
                .into_iter()
                .map(|s| {
                    if s == DEFAULT_LABEL {
                        Ok(GraphName::DefaultGraph)
                    } else {
                        NamedNode::new(&s).map(GraphName::from).map_err(Error::from)
                    }
                })
                .collect::<Result<Vec<_>>>()?;
            let imports: Vec<String> = serde_json::from_str(&value_string(&row, 8)?)?;
            e.imports = imports
                .into_iter()
                .map(|s| NamedNode::new(&s).map_err(Error::from))
                .collect::<Result<Vec<_>>>()?;
            e.applies_to.sort_by_key(|g| g.to_string());
            e.imports.sort();
            e.imports.dedup();
            let optional = |value: String| (!value.is_empty()).then_some(value);
            out.push((
                e,
                SchemaEntryMetadata {
                    source_kind: optional(value_string(&row, 9)?),
                    source_id: optional(value_string(&row, 10)?),
                    projector_version: optional(value_string(&row, 11)?),
                },
            ));
        }
        out.sort_by_key(|(e, _)| (e.role, e.graph.to_string()));
        Ok(out)
    }
}

/// The node id of a registration: graph plus role, so one graph can hold several roles.
fn entry_id(graph: &GraphName, role: SchemaRole) -> String {
    format!("{}\x1f{}", graph_label(graph), role.name())
}

fn graph_label(g: &GraphName) -> String {
    match g {
        GraphName::NamedNode(n) => n.as_str().to_owned(),
        _ => DEFAULT_LABEL.to_owned(),
    }
}

/// Seam over lbug's `QueryResult` item type: 0.22.3 yields `Vec<Value>`
/// directly, 0.23.1 yields a `Result` over the row, whose error type
/// 0.22.3 does not export, so it is never named here. Normalizing both
/// shapes through this trait lets every row-consumption site compile
/// unchanged against either version.
pub(crate) trait RowResult {
    fn row_result(self) -> std::result::Result<Vec<Value>, String>;
}

impl RowResult for Vec<Value> {
    fn row_result(self) -> std::result::Result<Vec<Value>, String> {
        Ok(self)
    }
}

impl<E: std::fmt::Display> RowResult for std::result::Result<Vec<Value>, E> {
    fn row_result(self) -> std::result::Result<Vec<Value>, String> {
        self.map_err(|e| e.to_string())
    }
}

/// Collects a query result into display-string rows; a row that fails to
/// materialize (lbug 0.23.1) is reported as a ladybug error, like every
/// other failure here.
fn collect_string_rows(result: lbug::QueryResult) -> Result<Vec<Vec<String>>> {
    result
        .map(|row| {
            row.row_result()
                .map(|row| row.iter().map(ToString::to_string).collect())
                .map_err(Error::Ladybug)
        })
        .collect()
}

fn value_string(row: &[Value], i: usize) -> Result<String> {
    match row.get(i) {
        Some(Value::String(s)) => Ok(s.clone()),
        Some(Value::Null(_)) => Ok(String::new()),
        Some(v) => Ok(v.to_string()),
        None => Err(Error::Other(format!("ladybug row has no column {i}"))),
    }
}

fn value_bool(row: &[Value], i: usize) -> Result<bool> {
    match row.get(i) {
        Some(Value::Bool(b)) => Ok(*b),
        Some(Value::Null(_)) => Ok(true),
        Some(v) => Ok(v.to_string() != "False" && v.to_string() != "false"),
        None => Err(Error::Other(format!("ladybug row has no column {i}"))),
    }
}

// ---------------------------------------------------------------------------
// Content projection: schema graphs as nodes and edges.
//
// The registry (`SchemaEntry` nodes) says *which* graphs hold schemas. The projection
// stores the schemas *themselves*: ontology classes and properties with `SUBCLASS_OF`,
// `EQUIVALENT_CLASS`, `DOMAIN` and `RANGE` edges, and SHACL shapes with
// `HAS_CONSTRAINT` edges linked back into the ontology via `TARGETS` and `ON_PROPERTY`.
// Re-projecting a graph replaces its nodes and edges; shapes are relinked globally
// afterwards, since their links may point into the rebuilt graph.

/// The node id of a content node: owning graph plus IRI, so two graphs can project the
/// same IRI without colliding.
fn content_id(graph_label: &str, iri: &str) -> String {
    format!("{graph_label}\x1f{iri}")
}

fn opt_int(v: Option<i64>) -> Value {
    match v {
        Some(i) => Value::Int64(i),
        None => Value::Null(LogicalType::Int64),
    }
}

fn subj_iri(t: &oxrdf::Triple) -> Option<String> {
    match &t.subject {
        oxrdf::NamedOrBlankNode::NamedNode(n) => Some(n.as_str().to_owned()),
        _ => None,
    }
}

/// A node id for `iri`: this graph's node when present, else any graph's node with the
/// same IRI (edge endpoints stubbed by another graph's projection stay connected).
fn resolve_node(
    pool: &std::collections::BTreeSet<String>,
    glabel: &str,
    iri: &str,
) -> Option<String> {
    let own = content_id(glabel, iri);
    if pool.contains(&own) {
        return Some(own);
    }
    pool.iter()
        .find(|id| id.ends_with(&format!("\x1f{iri}")))
        .cloned()
}

fn iri_of(term: &oxrdf::Term) -> Option<String> {
    match term {
        oxrdf::Term::NamedNode(n) => Some(n.as_str().to_owned()),
        _ => None,
    }
}

fn set_kind(
    map: &mut std::collections::BTreeMap<String, (String, String, String)>,
    s: String,
    kind: &str,
) {
    map.entry(s)
        .and_modify(|p| {
            if p.0 == "property" || p.0.is_empty() {
                p.0 = kind.to_owned();
            }
        })
        .or_insert_with(|| (kind.to_owned(), String::new(), String::new()));
}

fn literal_of(term: &oxrdf::Term) -> Option<String> {
    match term {
        oxrdf::Term::Literal(l) => Some(l.value().to_owned()),
        _ => None,
    }
}

impl LadybugSchemaStore {
    /// Deletes every projected content node of `graph` (classes, properties, shapes and
    /// their constraints, with their edges). Registry nodes are untouched.
    pub fn clear_content_projection(&self, graph: &GraphName) -> Result<()> {
        let conn = self.connection()?;
        let glabel = graph_label(graph);
        for table in [
            "OntologyClass",
            "OntologyProperty",
            "ShaclShape",
            "ShaclProperty",
        ] {
            let mut stmt = conn
                .prepare(&format!(
                    "MATCH (n:{table}) WHERE n.graph = $graph DETACH DELETE n"
                ))
                .map_err(|e| Error::Ladybug(e.to_string()))?;
            conn.execute(&mut stmt, vec![("graph", Value::String(glabel.clone()))])
                .map_err(|e| Error::Ladybug(e.to_string()))?;
        }
        Ok(())
    }

    /// The ids already stored for a node table, across all graphs (to skip duplicate
    /// stubs when an edge points at a class another graph projected).
    fn existing_ids(&self, table: &str) -> Result<std::collections::BTreeSet<String>> {
        Ok(self
            .cypher(&format!("MATCH (n:{table}) RETURN n.id"))?
            .into_iter()
            .filter_map(|r| r.into_iter().next())
            .collect())
    }

    /// Projects an ontology graph's triples: classes, properties, and the subclass,
    /// equivalence, domain and range edges. Returns `(classes, properties, edges)`.
    /// Callers clear the graph's projection first (see
    /// [`Self::clear_content_projection`]).
    #[allow(clippy::collapsible_if)] // the RDFS_COMMENT arms must not be collapsed (see below)
    pub fn project_ontology(
        &self,
        graph: &GraphName,
        triples: &[oxrdf::Triple],
    ) -> Result<(usize, usize, usize)> {
        let glabel = graph_label(graph);
        let mut classes: std::collections::BTreeMap<String, (String, String)> =
            std::collections::BTreeMap::new();
        let mut props: std::collections::BTreeMap<String, (String, String, String)> =
            std::collections::BTreeMap::new();
        let mut datatypes: std::collections::BTreeMap<String, std::collections::BTreeSet<String>> =
            std::collections::BTreeMap::new();
        // Declarations first, so labels/comments only attach to declared terms.
        for t in triples {
            let Some(s) = subj_iri(t) else {
                continue;
            };
            if t.predicate.as_str() != RDF_TYPE {
                continue;
            }
            let Some(o) = iri_of(&t.object) else {
                continue;
            };
            match o.as_str() {
                RDFS_CLASS | OWL_CLASS => {
                    classes.entry(s).or_default();
                }
                OWL_OBJECT_PROPERTY => set_kind(&mut props, s, "object"),
                OWL_DATATYPE_PROPERTY => set_kind(&mut props, s, "datatype"),
                OWL_ANNOTATION_PROPERTY => set_kind(&mut props, s, "annotation"),
                RDF_PROPERTY => set_kind(&mut props, s, "property"),
                _ => {}
            }
        }
        for t in triples {
            let (p, o) = (t.predicate.as_str(), &t.object);
            if p != RDFS_LABEL && p != RDFS_COMMENT {
                continue;
            }
            let (Some(s), Some(v)) = (subj_iri(t), literal_of(o)) else {
                continue;
            };
            if p == RDFS_LABEL {
                if let Some(c) = classes.get_mut(&s) {
                    if c.0.is_empty() {
                        c.0 = v;
                    }
                } else if let Some(pr) = props.get_mut(&s)
                    && pr.1.is_empty()
                {
                    pr.1 = v;
                }
            } else if let Some(c) = classes.get_mut(&s) {
                // A punned IRI that is a class owns the comment slot even when
                // it already holds one: its second rdfs:comment is dropped,
                // never handed to the property. Folding this test into the
                // `else if` condition above makes the class arm fail and fall
                // through to the property arm, so the nesting stays and
                // `clippy::collapsible_if` is allowed on this function.
                if c.1.is_empty() {
                    c.1 = v;
                }
            } else if let Some(pr) = props.get_mut(&s) {
                if pr.2.is_empty() {
                    pr.2 = v;
                }
            }
        }
        // Edges: (predicate-group, from-iri, to-iri).
        let mut subclass = Vec::new();
        let mut equiv = Vec::new();
        let mut domain = Vec::new();
        let mut range = Vec::new();
        for t in triples {
            let (Some(s), p) = (subj_iri(t), t.predicate.as_str()) else {
                continue;
            };
            let is_edge = matches!(
                p,
                OWL_SUBCLASS_OF
                    | OWL_EQUIVALENT_CLASS
                    | RDFS_DOMAIN
                    | RDFS_RANGE
                    | SDO_DOMAIN_INCLUDES
                    | SDO_RANGE_INCLUDES
            );
            if !is_edge {
                continue;
            }
            let Some(o) = iri_of(&t.object) else {
                continue;
            };
            match p {
                OWL_SUBCLASS_OF => subclass.push((s, o)),
                OWL_EQUIVALENT_CLASS => equiv.push((s, o)),
                RDFS_DOMAIN | SDO_DOMAIN_INCLUDES => domain.push((s, o)),
                _ if o.starts_with(XSD_NS) => {
                    datatypes.entry(s).or_default().insert(o);
                }
                _ => range.push((s, o)),
            }
        }
        let conn = self.connection()?;
        let mut have_classes = self.existing_ids("OntologyClass")?;
        let mut have_props = self.existing_ids("OntologyProperty")?;
        let mut class_inserts: Vec<Vec<Value>> = Vec::new();
        let mut class_rows: Vec<(String, String, String, String)> = classes
            .iter()
            .map(|(iri, (label, comment))| {
                (
                    content_id(&glabel, iri),
                    iri.clone(),
                    label.clone(),
                    comment.clone(),
                )
            })
            .collect();
        // Stubs for edge endpoints no graph projected (external classes). An IRI
        // projected by any graph is skipped: edges resolve to that node instead.
        let class_known = |iri: &str| {
            have_classes.contains(&content_id(&glabel, iri))
                || have_classes
                    .iter()
                    .any(|id| id.ends_with(&format!("\x1f{iri}")))
        };
        let mut stubs: Vec<String> = subclass
            .iter()
            .flat_map(|(a, b)| [a.clone(), b.clone()])
            .chain(equiv.iter().flat_map(|(a, b)| [a.clone(), b.clone()]))
            .chain(domain.iter().map(|(_, b)| b.clone()))
            .chain(range.iter().map(|(_, b)| b.clone()))
            .collect();
        stubs.sort();
        stubs.dedup();
        for iri in stubs {
            if classes.contains_key(&iri) || class_known(&iri) {
                continue;
            }
            class_rows.push((content_id(&glabel, &iri), iri, String::new(), String::new()));
        }
        for (id, iri, label, comment) in class_rows {
            if have_classes.insert(id.clone()) {
                let ns = namespace_of(&iri);
                class_inserts.push(vec![
                    Value::String(id),
                    Value::String(iri),
                    Value::String(label),
                    Value::String(comment),
                    Value::String(ns),
                    Value::String(glabel.clone()),
                ]);
            }
        }
        Self::batch_insert_nodes(
            &conn,
            "OntologyClass",
            &["id", "iri", "label", "comment", "namespace", "graph"],
            class_inserts,
        )?;
        let class_nodes = have_classes
            .iter()
            .filter(|id| id.starts_with(&format!("{glabel}\u{1f}")))
            .count();
        // NOTE: the graph's projection was cleared first, so every own-graph id above
        // is one this call inserted.
        let mut prop_inserts: Vec<Vec<Value>> = Vec::new();
        for (iri, (kind, label, comment)) in &props {
            let id = content_id(&glabel, iri);
            if have_props.insert(id.clone()) {
                let dts = datatypes.get(iri).cloned().unwrap_or_default();
                let ns = namespace_of(iri);
                prop_inserts.push(vec![
                    Value::String(id),
                    Value::String(iri.clone()),
                    Value::String(kind.clone()),
                    Value::String(label.clone()),
                    Value::String(comment.clone()),
                    Value::String(serde_json::to_string(&dts)?),
                    Value::String(ns),
                    Value::String(glabel.clone()),
                ]);
            }
        }
        // Stubs for properties only named by domain/range triples; same cross-graph
        // skip as for classes.
        let mut pstubs: Vec<String> = domain
            .iter()
            .map(|(a, _)| a.clone())
            .chain(range.iter().map(|(a, _)| a.clone()))
            .chain(datatypes.keys().cloned())
            .collect();
        pstubs.sort();
        pstubs.dedup();
        for iri in pstubs {
            let id = content_id(&glabel, &iri);
            if props.contains_key(&iri)
                || have_props.contains(&id)
                || have_props
                    .iter()
                    .any(|existing| existing.ends_with(&format!("\x1f{iri}")))
            {
                continue;
            }
            let dts = datatypes.get(&iri).cloned().unwrap_or_default();
            if have_props.insert(id.clone()) {
                let ns = namespace_of(&iri);
                prop_inserts.push(vec![
                    Value::String(id),
                    Value::String(iri),
                    Value::String(String::new()),
                    Value::String(String::new()),
                    Value::String(String::new()),
                    Value::String(serde_json::to_string(&dts)?),
                    Value::String(ns),
                    Value::String(glabel.clone()),
                ]);
            }
        }
        Self::batch_insert_nodes(
            &conn,
            "OntologyProperty",
            &[
                "id",
                "iri",
                "kind",
                "label",
                "comment",
                "rangeDatatypes",
                "namespace",
                "graph",
            ],
            prop_inserts,
        )?;
        let prop_nodes = have_props
            .iter()
            .filter(|id| id.starts_with(&format!("{glabel}\u{1f}")))
            .count();
        // Edges resolve to this graph's nodes first, then to any graph's node with the
        // same IRI, so projections that share classes stay connected.
        let mut edges = 0;
        for (rel, from_table, to_table, pairs, from_pool, to_pool) in [
            (
                "SUBCLASS_OF",
                "OntologyClass",
                "OntologyClass",
                &subclass,
                &have_classes,
                &have_classes,
            ),
            (
                "EQUIVALENT_CLASS",
                "OntologyClass",
                "OntologyClass",
                &equiv,
                &have_classes,
                &have_classes,
            ),
            (
                "DOMAIN",
                "OntologyProperty",
                "OntologyClass",
                &domain,
                &have_props,
                &have_classes,
            ),
            (
                "RANGE",
                "OntologyProperty",
                "OntologyClass",
                &range,
                &have_props,
                &have_classes,
            ),
        ] {
            let mut resolved = Vec::new();
            for (a, b) in pairs {
                if let (Some(from), Some(to)) = (
                    resolve_node(from_pool, &glabel, a),
                    resolve_node(to_pool, &glabel, b),
                ) {
                    resolved.push((from, to));
                }
            }
            edges += Self::batch_insert_rels(&conn, rel, from_table, to_table, &resolved)?;
        }
        Ok((class_nodes, prop_nodes, edges))
    }

    /// Projects a SHACL shapes graph's triples: shape and property-constraint nodes with
    /// `HAS_CONSTRAINT` edges. Returns `(shapes, constraints)`. Links back into the
    /// ontology (`TARGETS`, `ON_PROPERTY`) are rebuilt by [`Self::relink_shapes`].
    pub fn project_shapes(
        &self,
        graph: &GraphName,
        triples: &[oxrdf::Triple],
    ) -> Result<(usize, usize)> {
        let glabel = graph_label(graph);
        let mut by_subj: std::collections::BTreeMap<String, Vec<&oxrdf::Triple>> =
            std::collections::BTreeMap::new();
        for t in triples {
            by_subj.entry(t.subject.to_string()).or_default().push(t);
        }
        let objs = |key: &str, pred: &str| -> Vec<&oxrdf::Term> {
            by_subj
                .get(key)
                .map(|ts| {
                    ts.iter()
                        .filter(|t| t.predicate.as_str() == pred)
                        .map(|t| &t.object)
                        .collect()
                })
                .unwrap_or_default()
        };
        let conn = self.connection()?;
        let strings = |terms: Vec<&oxrdf::Term>| -> Vec<String> {
            terms.into_iter().filter_map(iri_of).collect()
        };
        let first_literal = |terms: Vec<&oxrdf::Term>| -> String {
            terms
                .into_iter()
                .filter_map(literal_of)
                .next()
                .unwrap_or_default()
        };
        let first_int = |terms: Vec<&oxrdf::Term>| -> Option<i64> {
            terms
                .into_iter()
                .filter_map(literal_of)
                .find_map(|v| v.parse().ok())
        };
        let first_iri = |terms: Vec<&oxrdf::Term>| -> String {
            terms
                .into_iter()
                .filter_map(iri_of)
                .next()
                .unwrap_or_default()
        };
        let is_true = |terms: Vec<&oxrdf::Term>| -> bool {
            terms
                .into_iter()
                .filter_map(literal_of)
                .any(|v| v == "true" || v == "1")
        };
        let mut shapes = 0;
        let mut constraints = 0;
        let mut shape_rows: Vec<Vec<Value>> = Vec::new();
        let mut constraint_rows: Vec<Vec<Value>> = Vec::new();
        let mut has_pairs: Vec<(String, String)> = Vec::new();
        let mut keys: Vec<String> = by_subj.keys().cloned().collect();
        keys.sort();
        for key in keys {
            let is_node_shape = objs(&key, RDF_TYPE)
                .into_iter()
                .filter_map(iri_of)
                .any(|c| c == sh("NodeShape"));
            if !is_node_shape {
                continue;
            }
            shapes += 1;
            let sid = content_id(&glabel, &key);
            let mut target_classes = strings(objs(&key, &sh("targetClass")));
            // A shape that is also a class instance targets that class implicitly.
            for t in objs(&key, RDF_TYPE) {
                let Some(c) = iri_of(t) else {
                    continue;
                };
                if !c.starts_with(SH_NS) && c != RDFS_CLASS && c != OWL_CLASS {
                    target_classes.push(c);
                }
            }
            target_classes.sort();
            target_classes.dedup();
            shape_rows.push(vec![
                Value::String(sid.clone()),
                Value::String(key.clone()),
                Value::String(serde_json::to_string(&target_classes)?),
                Value::String(serde_json::to_string(
                    &objs(&key, &sh("targetNode"))
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>(),
                )?),
                Value::String(serde_json::to_string(&strings(objs(
                    &key,
                    &sh("targetSubjectsOf"),
                )))?),
                Value::String(serde_json::to_string(&strings(objs(
                    &key,
                    &sh("targetObjectsOf"),
                )))?),
                Value::String(first_literal(objs(&key, &sh("message")))),
                Value::String(first_iri(objs(&key, &sh("severity")))),
                Value::Bool(is_true(objs(&key, &sh("deactivated")))),
                Value::String(namespace_of(bare_iri(&key))),
                Value::String(glabel.clone()),
            ]);
            let prop_terms: Vec<String> = objs(&key, &sh("property"))
                .into_iter()
                .map(ToString::to_string)
                .collect();
            for (i, pkey) in prop_terms.iter().enumerate() {
                constraints += 1;
                let cid = format!("{sid}#{i}");
                let path_terms = objs(pkey, &sh("path"));
                // A bare IRI with no triples of its own is its own path.
                let mut path = path_terms
                    .into_iter()
                    .filter_map(iri_of)
                    .next()
                    .unwrap_or_default();
                if path.is_empty() {
                    if pkey.starts_with("<") && pkey.ends_with(">") {
                        path = pkey.trim_matches(['<', '>']).to_owned();
                    } else {
                        // Blank path node: `^iri` for inverse paths, else the blank label.
                        path = objs(pkey, &sh("inversePath"))
                            .into_iter()
                            .filter_map(iri_of)
                            .next()
                            .map(|iri| format!("^{iri}"))
                            .unwrap_or_else(|| pkey.clone());
                    }
                }
                constraint_rows.push(vec![
                    Value::String(cid.clone()),
                    Value::String(sid.clone()),
                    Value::String(path.clone()),
                    Value::String(first_iri(objs(pkey, &sh("datatype")))),
                    Value::String(first_iri(objs(pkey, &sh("class")))),
                    Value::String(first_iri(objs(pkey, &sh("nodeKind")))),
                    opt_int(first_int(objs(pkey, &sh("minCount")))),
                    opt_int(first_int(objs(pkey, &sh("maxCount")))),
                    Value::String(first_literal(objs(pkey, &sh("pattern")))),
                    Value::String(first_literal(objs(pkey, &sh("minInclusive")))),
                    Value::String(first_literal(objs(pkey, &sh("maxInclusive")))),
                    Value::String(first_literal(objs(pkey, &sh("message")))),
                    Value::String(first_iri(objs(pkey, &sh("severity")))),
                    Value::Bool(is_true(objs(pkey, &sh("deactivated")))),
                    Value::String(namespace_of(bare_iri(&path))),
                    Value::String(glabel.clone()),
                ]);
                has_pairs.push((sid.clone(), cid));
            }
        }
        Self::batch_insert_nodes(
            &conn,
            "ShaclShape",
            &[
                "id",
                "shape",
                "targetClasses",
                "targetNodes",
                "targetSubjectsOf",
                "targetObjectsOf",
                "message",
                "severity",
                "deactivated",
                "namespace",
                "graph",
            ],
            shape_rows,
        )?;
        Self::batch_insert_nodes(
            &conn,
            "ShaclProperty",
            &[
                "id",
                "shapeId",
                "path",
                "datatype",
                "class",
                "nodeKind",
                "minCount",
                "maxCount",
                "pattern",
                "minInclusive",
                "maxInclusive",
                "message",
                "severity",
                "deactivated",
                "namespace",
                "graph",
            ],
            constraint_rows,
        )?;
        Self::batch_insert_rels(
            &conn,
            "HAS_CONSTRAINT",
            "ShaclShape",
            "ShaclProperty",
            &has_pairs,
        )?;
        Ok((shapes, constraints))
    }

    pub fn project_shapes_on(
        &self,
        conn: &Connection<'_>,
        graph: &GraphName,
        triples: &[oxrdf::Triple],
        scope: &NamespaceProjectionScope,
    ) -> Result<(usize, usize)> {
        let glabel = graph_label(graph);
        let mut by_subj: std::collections::BTreeMap<String, Vec<&oxrdf::Triple>> =
            std::collections::BTreeMap::new();
        for t in triples {
            by_subj.entry(t.subject.to_string()).or_default().push(t);
        }
        let objs = |key: &str, pred: &str| -> Vec<&oxrdf::Term> {
            by_subj
                .get(key)
                .map(|ts| {
                    ts.iter()
                        .filter(|t| t.predicate.as_str() == pred)
                        .map(|t| &t.object)
                        .collect()
                })
                .unwrap_or_default()
        };
        let strings = |terms: Vec<&oxrdf::Term>| -> Vec<String> {
            terms.into_iter().filter_map(iri_of).collect()
        };
        let first_literal = |terms: Vec<&oxrdf::Term>| -> String {
            terms
                .into_iter()
                .filter_map(literal_of)
                .next()
                .unwrap_or_default()
        };
        let first_int = |terms: Vec<&oxrdf::Term>| -> Option<i64> {
            terms
                .into_iter()
                .filter_map(literal_of)
                .find_map(|v| v.parse().ok())
        };
        let first_iri = |terms: Vec<&oxrdf::Term>| -> String {
            terms
                .into_iter()
                .filter_map(iri_of)
                .next()
                .unwrap_or_default()
        };
        let is_true = |terms: Vec<&oxrdf::Term>| -> bool {
            terms
                .into_iter()
                .filter_map(literal_of)
                .any(|v| v == "true" || v == "1")
        };
        let mut shapes = 0;
        let mut constraints = 0;
        let mut shape_rows: Vec<Vec<Value>> = Vec::new();
        let mut constraint_rows: Vec<Vec<Value>> = Vec::new();
        let mut has_pairs: Vec<(String, String)> = Vec::new();
        let mut keys: Vec<String> = by_subj.keys().cloned().collect();
        keys.sort();
        for key in keys {
            let is_node_shape = objs(&key, RDF_TYPE)
                .into_iter()
                .filter_map(iri_of)
                .any(|c| c == sh("NodeShape"));
            if !is_node_shape {
                continue;
            }
            shapes += 1;
            let sid = managed_content_id(scope, &glabel, &key);
            let mut target_classes = strings(objs(&key, &sh("targetClass")));
            for t in objs(&key, RDF_TYPE) {
                let Some(c) = iri_of(t) else {
                    continue;
                };
                if !c.starts_with(SH_NS) && c != RDFS_CLASS && c != OWL_CLASS {
                    target_classes.push(c);
                }
            }
            target_classes.sort();
            target_classes.dedup();
            shape_rows.push(vec![
                Value::String(sid.clone()),
                Value::String(key.clone()),
                Value::String(serde_json::to_string(&target_classes)?),
                Value::String(serde_json::to_string(
                    &objs(&key, &sh("targetNode"))
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>(),
                )?),
                Value::String(serde_json::to_string(&strings(objs(
                    &key,
                    &sh("targetSubjectsOf"),
                )))?),
                Value::String(serde_json::to_string(&strings(objs(
                    &key,
                    &sh("targetObjectsOf"),
                )))?),
                Value::String(first_literal(objs(&key, &sh("message")))),
                Value::String(first_iri(objs(&key, &sh("severity")))),
                Value::Bool(is_true(objs(&key, &sh("deactivated")))),
                Value::String(namespace_of(bare_iri(&key))),
                Value::String(glabel.clone()),
            ]);
            let prop_terms: Vec<String> = objs(&key, &sh("property"))
                .into_iter()
                .map(ToString::to_string)
                .collect();
            for (i, pkey) in prop_terms.iter().enumerate() {
                constraints += 1;
                let cid = format!("{sid}#{i}");
                let path_terms = objs(pkey, &sh("path"));
                let mut path = path_terms
                    .into_iter()
                    .filter_map(iri_of)
                    .next()
                    .unwrap_or_default();
                if path.is_empty() {
                    if pkey.starts_with('<') && pkey.ends_with('>') {
                        path = pkey.trim_matches(['<', '>']).to_owned();
                    } else {
                        path = objs(pkey, &sh("inversePath"))
                            .into_iter()
                            .filter_map(iri_of)
                            .next()
                            .map(|iri| format!("^{iri}"))
                            .unwrap_or_else(|| pkey.clone());
                    }
                }
                constraint_rows.push(vec![
                    Value::String(cid.clone()),
                    Value::String(sid.clone()),
                    Value::String(path.clone()),
                    Value::String(first_iri(objs(pkey, &sh("datatype")))),
                    Value::String(first_iri(objs(pkey, &sh("class")))),
                    Value::String(first_iri(objs(pkey, &sh("nodeKind")))),
                    opt_int(first_int(objs(pkey, &sh("minCount")))),
                    opt_int(first_int(objs(pkey, &sh("maxCount")))),
                    Value::String(first_literal(objs(pkey, &sh("pattern")))),
                    Value::String(first_literal(objs(pkey, &sh("minInclusive")))),
                    Value::String(first_literal(objs(pkey, &sh("maxInclusive")))),
                    Value::String(first_literal(objs(pkey, &sh("message")))),
                    Value::String(first_iri(objs(pkey, &sh("severity")))),
                    Value::Bool(is_true(objs(pkey, &sh("deactivated")))),
                    Value::String(namespace_of(bare_iri(&path))),
                    Value::String(glabel.clone()),
                ]);
                has_pairs.push((sid.clone(), cid));
            }
        }
        Self::batch_insert_nodes(
            conn,
            "ShaclShape",
            &[
                "id",
                "shape",
                "targetClasses",
                "targetNodes",
                "targetSubjectsOf",
                "targetObjectsOf",
                "message",
                "severity",
                "deactivated",
                "namespace",
                "graph",
            ],
            shape_rows,
        )?;
        Self::batch_insert_nodes(
            conn,
            "ShaclProperty",
            &[
                "id",
                "shapeId",
                "path",
                "datatype",
                "class",
                "nodeKind",
                "minCount",
                "maxCount",
                "pattern",
                "minInclusive",
                "maxInclusive",
                "message",
                "severity",
                "deactivated",
                "namespace",
                "graph",
            ],
            constraint_rows,
        )?;
        Self::batch_insert_rels(
            conn,
            "HAS_CONSTRAINT",
            "ShaclShape",
            "ShaclProperty",
            &has_pairs,
        )?;
        Ok((shapes, constraints))
    }

    /// Rebuilds the links from shapes into the ontology over all shapes: `TARGETS` from a
    /// shape's target classes to matching `OntologyClass` nodes (any graph), and
    /// `ON_PROPERTY` from a constraint's path to the matching `OntologyProperty` node.
    /// Returns the number of links. Run after every projection: rebuilding a graph deletes
    /// the class nodes its shapes pointed at.
    pub fn relink_shapes(&self) -> Result<usize> {
        let conn = self.connection()?;
        conn.query("MATCH ()-[r:TARGETS]->() DELETE r")
            .map_err(|e| Error::Ladybug(e.to_string()))?;
        conn.query("MATCH ()-[r:ON_PROPERTY]->() DELETE r")
            .map_err(|e| Error::Ladybug(e.to_string()))?;
        let mut mk_targets = conn
            .prepare(
                "MATCH (s:ShaclShape) WHERE s.id = $shape MATCH (c:OntologyClass) WHERE c.iri = $iri \
                 CREATE (s)-[:TARGETS]->(c)",
            )
            .map_err(|e| Error::Ladybug(e.to_string()))?;
        for row in self.cypher("MATCH (s:ShaclShape) RETURN s.id, s.targetClasses")? {
            let (Some(sid), Some(targets)) = (row.first(), row.get(1)) else {
                continue;
            };
            let iris: Vec<String> = serde_json::from_str(targets).map_err(|e| {
                Error::Other(format!(
                    "corrupt stored targetClasses on shape '{sid}': {e}"
                ))
            })?;
            for iri in iris {
                conn.execute(
                    &mut mk_targets,
                    vec![
                        ("shape", Value::String(sid.clone())),
                        ("iri", Value::String(iri)),
                    ],
                )
                .map_err(|e| Error::Ladybug(e.to_string()))?;
            }
        }
        let mut mk_on = conn
            .prepare(
                "MATCH (p:ShaclProperty) WHERE p.id = $prop MATCH (o:OntologyProperty) WHERE o.iri = $iri \
                 CREATE (p)-[:ON_PROPERTY]->(o)",
            )
            .map_err(|e| Error::Ladybug(e.to_string()))?;
        for row in self.cypher("MATCH (p:ShaclProperty) RETURN p.id, p.path")? {
            let (Some(pid), Some(path)) = (row.first(), row.get(1)) else {
                continue;
            };
            let iri = path.strip_prefix('^').unwrap_or(path);
            if !iri.contains("://") {
                continue;
            }
            conn.execute(
                &mut mk_on,
                vec![
                    ("prop", Value::String(pid.clone())),
                    ("iri", Value::String(iri.to_owned())),
                ],
            )
            .map_err(|e| Error::Ladybug(e.to_string()))?;
        }
        let count = |cypher: &str| -> Result<usize> {
            Ok(self
                .cypher(cypher)?
                .first()
                .and_then(|r| r.first())
                .and_then(|v| v.parse().ok())
                .unwrap_or(0))
        };
        Ok(count("MATCH ()-[r:TARGETS]->() RETURN count(r)")?
            + count("MATCH ()-[r:ON_PROPERTY]->() RETURN count(r)")?)
    }

    /// Runs Cypher with parameters (see [`Self::cypher`]), returning display strings.
    pub fn cypher_params(
        &self,
        cypher: &str,
        params: Vec<(&str, Value)>,
    ) -> Result<Vec<Vec<String>>> {
        let conn = self.connection()?;
        let mut stmt = conn
            .prepare(cypher)
            .map_err(|e| Error::Ladybug(e.to_string()))?;
        let result = conn
            .execute(&mut stmt, params)
            .map_err(|e| Error::Ladybug(e.to_string()))?;
        collect_string_rows(result)
    }

    /// Records an explicit prefix for a namespace IRI (e.g. harvested from a Turtle
    /// document's `@prefix` declarations). The prefix sticks: [`Self::refresh_namespaces`]
    /// keeps existing prefixes and only derives new ones. A prefix taken by another
    /// namespace is left alone.
    pub fn set_prefix(&self, iri: &str, prefix: &str) -> Result<()> {
        if iri.is_empty() || prefix.is_empty() {
            return Ok(());
        }
        let rows = self.cypher_params("MATCH (n:Namespace) RETURN n.iri, n.prefix", vec![])?;
        let mut taken: std::collections::BTreeSet<String> = BTreeSet::new();
        let mut owned: Option<String> = None;
        for row in rows {
            if row.len() < 2 {
                continue;
            }
            taken.insert(row[1].clone());
            if row[0] == iri {
                owned = Some(row[1].clone());
            }
        }
        if owned.as_deref() == Some(prefix) {
            return Ok(());
        }
        if taken.contains(prefix) {
            return Ok(());
        }
        let conn = self.connection()?;
        if owned.is_some() {
            let mut stmt = conn
                .prepare("MATCH (n:Namespace) WHERE n.iri = $iri SET n.prefix = $prefix")
                .map_err(|e| Error::Ladybug(e.to_string()))?;
            conn.execute(
                &mut stmt,
                vec![
                    ("iri", Value::String(iri.to_owned())),
                    ("prefix", Value::String(prefix.to_owned())),
                ],
            )
            .map_err(|e| Error::Ladybug(e.to_string()))?;
        } else {
            let mut stmt = conn
                .prepare(
                    "CREATE (:Namespace {iri: $iri, prefix: $prefix, sourceGraphs: $graphs, termCount: $count})",
                )
                .map_err(|e| Error::Ladybug(e.to_string()))?;
            conn.execute(
                &mut stmt,
                vec![
                    ("iri", Value::String(iri.to_owned())),
                    ("prefix", Value::String(prefix.to_owned())),
                    ("graphs", Value::String("[]".to_owned())),
                    ("count", Value::Int64(0)),
                ],
            )
            .map_err(|e| Error::Ladybug(e.to_string()))?;
        }
        Ok(())
    }

    /// Backfills the `namespace` property on content nodes projected before namespaces
    /// existed (or with an empty one), deriving it from each node's own IRI.
    fn backfill_namespaces(&self) -> Result<()> {
        let conn = self.connection()?;
        for (table, source) in [
            ("OntologyClass", "iri"),
            ("OntologyProperty", "iri"),
            ("ShaclShape", "shape"),
            ("ShaclProperty", "path"),
        ] {
            let rows = self.cypher(&format!(
                "MATCH (n:{table}) WHERE n.namespace IS NULL OR n.namespace = '' \
                 RETURN n.id, n.{source}"
            ))?;
            if rows.is_empty() {
                continue;
            }
            let mut stmt = conn
                .prepare(&format!(
                    "MATCH (n:{table}) WHERE n.id = $id SET n.namespace = $namespace"
                ))
                .map_err(|e| Error::Ladybug(e.to_string()))?;
            for row in rows {
                if row.len() < 2 {
                    continue;
                }
                conn.execute(
                    &mut stmt,
                    vec![
                        ("id", Value::String(row[0].clone())),
                        ("namespace", Value::String(namespace_of(bare_iri(&row[1])))),
                    ],
                )
                .map_err(|e| Error::Ladybug(e.to_string()))?;
            }
        }
        Ok(())
    }

    /// Rebuilds the `Namespace` inventory from the projected content and the triple
    /// rows: one node per namespace with its term and triple counts and source graphs.
    /// Existing prefixes stick; brand-new namespaces get derived ones. Returns the
    /// number of namespaces.
    pub fn refresh_namespaces(&self) -> Result<usize> {
        self.backfill_namespaces()?;
        let mut prefixes: std::collections::BTreeMap<String, String> =
            std::collections::BTreeMap::new();
        for row in self.cypher("MATCH (n:Namespace) RETURN n.iri, n.prefix")? {
            if row.len() == 2 && !row[1].is_empty() {
                prefixes.insert(row[0].clone(), row[1].clone());
            }
        }
        let mut taken: std::collections::BTreeSet<String> = prefixes.values().cloned().collect();
        let mut terms: std::collections::BTreeMap<String, (usize, BTreeSet<String>)> =
            std::collections::BTreeMap::new();
        let mut triple_counts: std::collections::BTreeMap<String, (usize, BTreeSet<String>)> =
            std::collections::BTreeMap::new();
        for table in [
            "OntologyClass",
            "OntologyProperty",
            "ShaclShape",
            "ShaclProperty",
        ] {
            for row in self.cypher(&format!(
                "MATCH (n:{table}) WHERE NOT n.namespace = '' RETURN n.namespace, n.graph"
            ))? {
                if row.len() < 2 || row[0].is_empty() {
                    continue;
                }
                let e = terms.entry(row[0].clone()).or_insert((0, BTreeSet::new()));
                e.0 += 1;
                e.1.insert(row[1].clone());
            }
        }
        for row in self.cypher(
            "MATCH ()-[r:Statement]->() WHERE NOT r.namespace = '' RETURN r.namespace, r.graph",
        )? {
            if row.len() < 2 || row[0].is_empty() {
                continue;
            }
            let e = triple_counts
                .entry(row[0].clone())
                .or_insert((0, BTreeSet::new()));
            e.0 += 1;
            e.1.insert(row[1].clone());
        }
        let conn = self.connection()?;
        conn.query("MATCH (n:Namespace) DETACH DELETE n")
            .map_err(|e| Error::Ladybug(e.to_string()))?;
        let mut mk = conn
            .prepare(
                "CREATE (:Namespace {iri: $iri, prefix: $prefix, sourceGraphs: $graphs, termCount: $count, triples: $triples})",
            )
            .map_err(|e| Error::Ladybug(e.to_string()))?;
        let mut iris: BTreeSet<String> = terms.keys().cloned().collect();
        iris.extend(triple_counts.keys().cloned());
        for iri in &iris {
            let prefix = prefixes
                .get(iri)
                .cloned()
                .unwrap_or_else(|| auto_prefix(iri, &mut taken));
            taken.insert(prefix.clone());
            let mut graphs: BTreeSet<String> = BTreeSet::new();
            let mut count = 0;
            let mut triples = 0;
            if let Some((c, g)) = terms.get(iri) {
                count = *c;
                graphs.extend(g.iter().cloned());
            }
            if let Some((c, g)) = triple_counts.get(iri) {
                triples = *c;
                graphs.extend(g.iter().cloned());
            }
            // Graph tokens are `<iri>`/`_:label`/`DEFAULT`; inventory shows plain IRIs.
            let graphs: Vec<String> = graphs
                .into_iter()
                .map(|g| {
                    g.strip_prefix('<')
                        .and_then(|s| s.strip_suffix('>'))
                        .unwrap_or(&g)
                        .to_owned()
                })
                .collect();
            conn.execute(
                &mut mk,
                vec![
                    ("iri", Value::String(iri.clone())),
                    ("prefix", Value::String(prefix)),
                    ("graphs", Value::String(serde_json::to_string(&graphs)?)),
                    ("count", Value::Int64(count as i64)),
                    ("triples", Value::Int64(triples as i64)),
                ],
            )
            .map_err(|e| Error::Ladybug(e.to_string()))?;
        }
        Ok(iris.len())
    }

    /// Every namespace, ordered by prefix.
    pub fn list_namespaces(&self) -> Result<Vec<NamespaceInfo>> {
        let mut out = Vec::new();
        for row in
            self.cypher("MATCH (n:Namespace) RETURN n.iri, n.prefix, n.sourceGraphs, n.termCount, n.triples ORDER BY n.prefix")?
        {
            if row.len() < 4 {
                continue;
            }
            let graphs: Vec<String> = serde_json::from_str(&row[2]).map_err(|e| {
                Error::Other(format!(
                    "corrupt stored sourceGraphs on namespace '{}': {e}",
                    row[0]
                ))
            })?;
            out.push(NamespaceInfo {
                iri: row[0].clone(),
                prefix: row[1].clone(),
                graphs,
                terms: row[3].parse().unwrap_or(0),
                triples: row.get(4).and_then(|v| v.parse().ok()).unwrap_or(0),
            });
        }
        Ok(out)
    }

    /// Bulk node insert: one multi-`CREATE` with numbered parameters per chunk instead of
    /// one transaction per row (orders of magnitude faster on large documents). Each inner
    /// vec holds the column values in `cols` order.
    fn batch_insert_nodes(
        conn: &Connection<'_>,
        table: &str,
        cols: &[&str],
        rows: Vec<Vec<Value>>,
    ) -> Result<()> {
        const BATCH: usize = 500;
        for chunk in rows.chunks(BATCH) {
            let mut owned: Vec<(String, Value)> = Vec::new();
            let mut patterns = Vec::new();
            for (i, row) in chunk.iter().enumerate() {
                debug_assert_eq!(row.len(), cols.len());
                let mut assigns = Vec::new();
                for (j, col) in cols.iter().enumerate() {
                    let name = format!("p{i}_{j}");
                    assigns.push(format!("{col}: ${name}"));
                    owned.push((name, row[j].clone()));
                }
                patterns.push(format!("(:{table} {{{}}})", assigns.join(", ")));
            }
            let mut stmt = conn
                .prepare(&format!("CREATE {}", patterns.join(", ")))
                .map_err(|e| Error::Ladybug(e.to_string()))?;
            conn.execute(
                &mut stmt,
                owned.iter().map(|(k, v)| (k.as_str(), v.clone())).collect(),
            )
            .map_err(|e| Error::Ladybug(e.to_string()))?;
        }
        Ok(())
    }

    /// Bulk relationship insert between known node ids via `UNWIND` over parallel id
    /// lists (Ladybug list extraction is 1-based). Returns relationships created.
    fn batch_insert_rels(
        conn: &Connection<'_>,
        rel: &str,
        from_table: &str,
        to_table: &str,
        pairs: &[(String, String)],
    ) -> Result<usize> {
        const BATCH: usize = 500;
        let mut n = 0;
        for chunk in pairs.chunks(BATCH) {
            let from: Vec<Value> = chunk
                .iter()
                .map(|(a, _)| Value::String(a.clone()))
                .collect();
            let to: Vec<Value> = chunk
                .iter()
                .map(|(_, b)| Value::String(b.clone()))
                .collect();
            let m = chunk.len();
            let mut stmt = conn
                .prepare(&format!(
                    "UNWIND range(1, {m}) AS i MATCH (a:{from_table}) WHERE a.id = $from[i] \
                 MATCH (b:{to_table}) WHERE b.id = $to[i] CREATE (a)-[:{rel}]->(b)"
                ))
                .map_err(|e| Error::Ladybug(e.to_string()))?;
            conn.execute(
                &mut stmt,
                vec![
                    ("from", Value::List(LogicalType::String, from)),
                    ("to", Value::List(LogicalType::String, to)),
                ],
            )
            .map_err(|e| Error::Ladybug(e.to_string()))?;
            n += chunk.len();
        }
        Ok(n)
    }

    /// Bulk Statement insert via UNWIND (no COPY FROM). Each row is (from, to, predicate, graph, namespace, ord).
    fn batch_insert_statements_on(
        conn: &Connection<'_>,
        rows: &[(String, String, String, String, String, i64)],
    ) -> Result<usize> {
        const BATCH: usize = 500;
        let mut n = 0;
        for chunk in rows.chunks(BATCH) {
            let from: Vec<Value> = chunk.iter().map(|r| Value::String(r.0.clone())).collect();
            let to: Vec<Value> = chunk.iter().map(|r| Value::String(r.1.clone())).collect();
            let pred: Vec<Value> = chunk.iter().map(|r| Value::String(r.2.clone())).collect();
            let graph: Vec<Value> = chunk.iter().map(|r| Value::String(r.3.clone())).collect();
            let ns: Vec<Value> = chunk.iter().map(|r| Value::String(r.4.clone())).collect();
            let ord: Vec<Value> = chunk.iter().map(|r| Value::Int64(r.5)).collect();
            let m = chunk.len();
            let mut stmt = conn
                .prepare(&format!(
                    "UNWIND range(1, {m}) AS i MATCH (a:RdfNode) WHERE a.id = $from[i]                      MATCH (b:RdfNode) WHERE b.id = $to[i]                      CREATE (a)-[:Statement {{predicate: $pred[i], graph: $graph[i], namespace: $ns[i], ord: $ord[i]}}]->(b)"
                ))
                .map_err(|e| Error::Ladybug(e.to_string()))?;
            conn.execute(
                &mut stmt,
                vec![
                    ("from", Value::List(LogicalType::String, from)),
                    ("to", Value::List(LogicalType::String, to)),
                    ("pred", Value::List(LogicalType::String, pred)),
                    ("graph", Value::List(LogicalType::String, graph)),
                    ("ns", Value::List(LogicalType::String, ns)),
                    ("ord", Value::List(LogicalType::Int64, ord)),
                ],
            )
            .map_err(|e| Error::Ladybug(e.to_string()))?;
            n += chunk.len();
        }
        Ok(n)
    }
    /// Stage CSV rows in a freshly created, exclusive temporary directory. Returning the
    /// `TempDir` keeps it alive for the caller and removes it on drop; `O_EXCL` creation
    /// means a pre-planted symlink or stale directory can never be followed.
    fn write_copy_csv(
        header: &[&str],
        rows: &[Vec<String>],
    ) -> Result<(tempfile::TempDir, PathBuf)> {
        fn esc(s: &str) -> String {
            let mut o = String::with_capacity(s.len() + 2);
            o.push('"');
            for c in s.chars() {
                if c == '"' {
                    o.push('"');
                }
                o.push(c);
            }
            o.push('"');
            o
        }
        let dir = tempfile::Builder::new()
            .prefix("ontobug-copy-")
            .tempdir()
            .map_err(|e| Error::Ladybug(e.to_string()))?;
        let mut text = String::new();
        text.push_str(&header.iter().map(|h| esc(h)).collect::<Vec<_>>().join(","));
        text.push('\n');
        for r in rows {
            text.push_str(&r.iter().map(|c| esc(c)).collect::<Vec<_>>().join(","));
            text.push('\n');
        }
        let path = dir.path().join("copy.csv");
        std::fs::write(&path, text).map_err(|e| Error::Ladybug(e.to_string()))?;
        Ok((dir, path))
    }

    /// The `COPY` statement for a staged CSV path. The path is escaped as a Ladybug
    /// string literal so a `'` in a temporary directory cannot terminate it.
    fn copy_csv_statement(table: &str, path: &Path) -> String {
        format!(
            "COPY {table} FROM '{}' (HEADER true, PARALLEL=FALSE)",
            crate::diff::esc(&path.to_string_lossy())
        )
    }

    /// One native `COPY` of CSV rows into a table (skipped when empty). Quoted
    /// newlines need a single-threaded read.
    fn copy_csv(
        conn: &Connection<'_>,
        table: &str,
        header: &[&str],
        rows: &[Vec<String>],
    ) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let (_dir, path) = Self::write_copy_csv(header, rows)?;
        conn.query(&Self::copy_csv_statement(table, &path))
            .map_err(|e| Error::Ladybug(e.to_string()))?;
        Ok(())
    }

    /// A term as an `RdfNode` row: id (the N-Triples token), kind, bare value,
    /// datatype/lang (literals) and namespace.
    fn node_row(term: &oxrdf::Term) -> (String, Vec<String>) {
        match term {
            oxrdf::Term::NamedNode(n) => {
                let iri = n.as_str().to_owned();
                (
                    format!("<{iri}>"),
                    vec![
                        format!("<{iri}>"),
                        "iri".to_owned(),
                        iri.clone(),
                        String::new(),
                        String::new(),
                        namespace_of(&iri),
                    ],
                )
            }
            oxrdf::Term::BlankNode(b) => {
                let label = b.as_str().to_owned();
                (
                    format!("_:{label}"),
                    vec![
                        format!("_:{label}"),
                        "blank".to_owned(),
                        label,
                        String::new(),
                        String::new(),
                        String::new(),
                    ],
                )
            }
            oxrdf::Term::Literal(l) => {
                let id = l.to_string();
                (
                    id,
                    vec![
                        l.to_string(),
                        "literal".to_owned(),
                        l.value().to_owned(),
                        l.datatype().as_str().to_owned(),
                        l.language().unwrap_or_default().to_owned(),
                        String::new(),
                    ],
                )
            }
            oxrdf::Term::Triple(t) => {
                let id = t.to_string();
                (
                    id,
                    vec![
                        t.to_string(),
                        "triple".to_owned(),
                        t.to_string(),
                        String::new(),
                        String::new(),
                        String::new(),
                    ],
                )
            }
        }
    }

    /// Ingests triples as nodes and edges: distinct terms become `RdfNode` rows
    /// (deduplicated against the store), one `Statement` rel per distinct triple
    /// (deduplicated within the batch and against the affected graphs). Both go in
    /// with one native `COPY` per table. Returns statements inserted.
    pub fn ingest_quads(&self, items: &[(String, oxrdf::Triple)]) -> Result<usize> {
        // Distinct triples first (RDF is a set).
        let mut seen = BTreeSet::new();
        let mut triples: Vec<(String, oxrdf::Triple)> = Vec::new();
        for (graph, t) in items {
            let key = (
                graph.clone(),
                t.subject.to_string(),
                t.predicate.to_string(),
                t.object.to_string(),
            );
            if seen.insert(key) {
                triples.push((graph.clone(), t.clone()));
            }
        }
        if triples.is_empty() {
            return Ok(0);
        }
        // Nodes, deduplicated against the store.
        let mut have: BTreeSet<String> = self
            .cypher("MATCH (n:RdfNode) RETURN n.id")?
            .into_iter()
            .filter_map(|r| r.into_iter().next())
            .collect();
        let mut node_rows: Vec<Vec<String>> = Vec::new();
        // (from-id, to-id, predicate, graph, namespace) per statement, in order.
        let mut rel_keys: Vec<(String, String, String, String, String)> = Vec::new();
        for (graph, t) in &triples {
            let (sid, srow) = Self::node_row(&t.subject.clone().into());
            let (oid, orow) = Self::node_row(&t.object);
            if have.insert(sid.clone()) {
                node_rows.push(srow);
            }
            if have.insert(oid.clone()) {
                node_rows.push(orow);
            }
            let pred = t.predicate.as_str().to_owned();
            let ns = match &t.subject {
                oxrdf::NamedOrBlankNode::NamedNode(n) => namespace_of(n.as_str()),
                _ => String::new(),
            };
            rel_keys.push((sid, oid, pred, graph.clone(), ns));
        }
        // Ordinals continue per graph after existing statements.
        let graphs: BTreeSet<String> = rel_keys.iter().map(|(_, _, _, g, _)| g.clone()).collect();
        let mut next: std::collections::BTreeMap<String, i64> = std::collections::BTreeMap::new();
        for g in &graphs {
            let max: i64 = self
                .cypher_params(
                    "MATCH ()-[r:Statement]->() WHERE r.graph = $graph RETURN max(r.ord)",
                    vec![("graph", Value::String(g.clone()))],
                )?
                .first()
                .and_then(|r| r.first())
                .and_then(|v| v.parse().ok())
                .unwrap_or(-1);
            next.insert(g.clone(), max + 1);
        }
        // Existing statements of the affected graphs, to keep set semantics.
        let mut have_rels = BTreeSet::new();
        for g in &graphs {
            for row in self.cypher_params(
                "MATCH (a:RdfNode)-[r:Statement]->(b:RdfNode) WHERE r.graph = $graph \
                 RETURN a.id, r.predicate, b.id",
                vec![("graph", Value::String(g.clone()))],
            )? {
                if row.len() == 3 {
                    have_rels.insert((row[0].clone(), row[1].clone(), row[2].clone()));
                }
            }
        }
        let conn = self.connection()?;
        Self::copy_csv(
            &conn,
            "RdfNode",
            &["id", "kind", "value", "datatype", "lang", "namespace"],
            &node_rows,
        )?;
        let mut rel_rows: Vec<Vec<String>> = Vec::new();
        for (from, to, pred, graph, ns) in rel_keys {
            if !have_rels.insert((from.clone(), pred.clone(), to.clone())) {
                continue;
            }
            let ord = next.entry(graph.clone()).or_insert(0);
            rel_rows.push(vec![from, to, pred, graph, ns, ord.to_string()]);
            *ord += 1;
        }
        Self::copy_csv(
            &conn,
            "Statement",
            &["FROM", "TO", "predicate", "graph", "namespace", "ord"],
            &rel_rows,
        )?;
        Ok(rel_rows.len())
    }

    /// Deletes every statement of a graph (by graph token, see [`graph_token`]), then
    /// the nodes orphaned by it (terms used only by that graph).
    pub fn delete_graph_triples(&self, graph: &str) -> Result<()> {
        let conn = self.connection()?;
        let mut stmt = conn
            .prepare("MATCH ()-[r:Statement]->() WHERE r.graph = $graph DELETE r")
            .map_err(|e| Error::Ladybug(e.to_string()))?;
        conn.execute(&mut stmt, vec![("graph", Value::String(graph.to_owned()))])
            .map_err(|e| Error::Ladybug(e.to_string()))?;
        conn.query("MATCH (n:RdfNode) WHERE NOT (n)--() DELETE n")
            .map_err(|e| Error::Ladybug(e.to_string()))?;
        Ok(())
    }

    /// A row of a statement join: subject and object ids (N-Triples tokens), the bare
    /// predicate IRI, the object node's value (the literal lexicon, if literal) and
    /// the statement namespace.
    fn statement_rows(&self, where_graph: Option<&str>) -> Result<Vec<Vec<String>>> {
        let (filter, params) = match where_graph {
            Some(g) => (
                "WHERE r.graph = $graph ".to_owned(),
                vec![("graph", Value::String(g.to_owned()))],
            ),
            None => (String::new(), Vec::new()),
        };
        let order = match where_graph {
            Some(_) => "ORDER BY r.ord",
            None => "ORDER BY r.graph, r.ord",
        };
        let conn = self.connection()?;
        let mut stmt = conn
            .prepare(&format!(
                "MATCH (a:RdfNode)-[r:Statement]->(b:RdfNode) {filter}RETURN a.id, r.predicate, b.id, b.value, r.namespace, r.graph {order}"
            ))
            .map_err(|e| Error::Ladybug(e.to_string()))?;
        let result = conn
            .execute(&mut stmt, params)
            .map_err(|e| Error::Ladybug(e.to_string()))?;
        collect_string_rows(result)
    }

    /// The triples of a graph in document order.
    pub fn read_triples(&self, graph: &str) -> Result<Vec<TripleRow>> {
        let mut out = Vec::new();
        for row in self.statement_rows(Some(graph))? {
            if row.len() < 6 {
                continue;
            }
            out.push(TripleRow {
                graph: graph.to_owned(),
                subject: row[0].clone(),
                predicate: format!("<{}>", row[1]),
                object: row[2].clone(),
                lex: row[3].clone(),
                namespace: row[4].clone(),
            });
        }
        Ok(out)
    }

    /// Every triple, ordered by graph then document order.
    pub fn read_all_triples_ordered(&self) -> Result<Vec<TripleRow>> {
        let mut out = Vec::new();
        for row in self.statement_rows(None)? {
            if row.len() < 6 {
                continue;
            }
            out.push(TripleRow {
                subject: row[0].clone(),
                predicate: format!("<{}>", row[1]),
                object: row[2].clone(),
                lex: row[3].clone(),
                namespace: row[4].clone(),
                graph: row[5].clone(),
            });
        }
        Ok(out)
    }

    /// The number of statements, overall or for one graph token.
    pub fn count_triples(&self, graph: Option<&str>) -> Result<usize> {
        let rows = match graph {
            Some(g) => self.cypher_params(
                "MATCH ()-[r:Statement]->() WHERE r.graph = $graph RETURN count(r)",
                vec![("graph", Value::String(g.to_owned()))],
            )?,
            None => self.cypher("MATCH ()-[r:Statement]->() RETURN count(r)")?,
        };
        Ok(rows
            .first()
            .and_then(|r| r.first())
            .and_then(|v| v.parse().ok())
            .unwrap_or(0))
    }
}

impl LadybugSchemaStore {
    pub fn connect(&self) -> Result<Connection<'_>> {
        self.connection()
    }

    pub fn upsert_on(
        &self,
        conn: &Connection<'_>,
        entry: &SchemaGraph,
        scope: &NamespaceProjectionScope,
    ) -> Result<()> {
        if !graph_in_scope(scope, &graph_token(entry.graph.as_ref())) {
            return Err(Error::Other(format!(
                "graph {} is outside namespace scope {}",
                entry.graph, scope.namespace_key
            )));
        }
        let mut e = entry.clone();
        e.applies_to.sort_by_key(|g| g.to_string());
        e.imports.sort();
        e.imports.dedup();
        let id = entry_id(&e.graph, e.role);
        let mut del = conn
            .prepare("MATCH (e:SchemaEntry) WHERE e.id = $id DETACH DELETE e")
            .map_err(|e| Error::Ladybug(e.to_string()))?;
        conn.execute(&mut del, vec![("id", Value::String(id.clone()))])
            .map_err(|e| Error::Ladybug(e.to_string()))?;
        let mut create = conn
            .prepare(
                "CREATE (:SchemaEntry {id: $id, graph: $graph, role: $role, ontologyIri: $ontologyIri, version: $version, sha256: $sha256, active: $active, loadedAt: $loadedAt, appliesTo: $appliesTo, imports: $imports, sourceKind: $sourceKind, sourceId: $sourceId, projectorVersion: $projectorVersion})",
            )
            .map_err(|e| Error::Ladybug(e.to_string()))?;
        conn.execute(
            &mut create,
            vec![
                ("id", Value::String(id)),
                ("graph", Value::String(graph_label(&e.graph))),
                ("role", Value::String(e.role.name().to_owned())),
                (
                    "ontologyIri",
                    Value::String(
                        e.iri
                            .as_ref()
                            .map(|i| i.as_str().to_owned())
                            .unwrap_or_default(),
                    ),
                ),
                (
                    "version",
                    Value::String(e.version.clone().unwrap_or_default()),
                ),
                (
                    "sha256",
                    Value::String(e.sha256.clone().unwrap_or_default()),
                ),
                ("active", Value::Bool(e.active)),
                (
                    "loadedAt",
                    Value::String(e.loaded_at.clone().unwrap_or_default()),
                ),
                (
                    "appliesTo",
                    Value::String(serde_json::to_string(
                        &e.applies_to.iter().map(graph_label).collect::<Vec<_>>(),
                    )?),
                ),
                (
                    "imports",
                    Value::String(serde_json::to_string(
                        &e.imports
                            .iter()
                            .map(|i| i.as_str().to_owned())
                            .collect::<Vec<_>>(),
                    )?),
                ),
                ("sourceKind", Value::String(String::new())),
                ("sourceId", Value::String(String::new())),
                ("projectorVersion", Value::String(String::new())),
            ],
        )
        .map_err(|e| Error::Ladybug(e.to_string()))?;
        Ok(())
    }

    pub fn remove_graph_on(
        &self,
        conn: &Connection<'_>,
        graph: &GraphName,
        scope: &NamespaceProjectionScope,
    ) -> Result<()> {
        if !graph_in_scope(scope, &graph_token(graph.as_ref())) {
            return Err(Error::Other(format!(
                "graph {} is outside namespace scope {}",
                graph, scope.namespace_key
            )));
        }
        let mut stmt = conn
            .prepare("MATCH (e:SchemaEntry) WHERE e.graph = $graph DETACH DELETE e")
            .map_err(|e| Error::Ladybug(e.to_string()))?;
        conn.execute(
            &mut stmt,
            vec![("graph", Value::String(graph_label(graph)))],
        )
        .map_err(|e| Error::Ladybug(e.to_string()))?;
        Ok(())
    }

    pub fn relink_shapes_on(
        &self,
        conn: &Connection<'_>,
        scope: &NamespaceProjectionScope,
    ) -> Result<usize> {
        // scope-safe relink: only relink shapes whose graph is in scope
        let mut shape_rows_stmt = conn
            .prepare("MATCH (s:ShaclShape) RETURN s.id, s.targetClasses, s.graph")
            .map_err(|e| Error::Ladybug(e.to_string()))?;
        let shape_rows = collect_string_rows(
            conn.execute(&mut shape_rows_stmt, vec![])
                .map_err(|e| Error::Ladybug(e.to_string()))?,
        )?;
        let mut prop_rows_stmt = conn
            .prepare("MATCH (p:ShaclProperty) RETURN p.id, p.path, p.graph")
            .map_err(|e| Error::Ladybug(e.to_string()))?;
        let prop_rows = collect_string_rows(
            conn.execute(&mut prop_rows_stmt, vec![])
                .map_err(|e| Error::Ladybug(e.to_string()))?,
        )?;
        // delete existing TARGETS/ON_PROPERTY for in-scope shapes/props
        for row in &shape_rows {
            if row.len() < 3 || !graph_in_scope(scope, &row[2]) {
                continue;
            }
            let mut del = conn
                .prepare("MATCH (s:ShaclShape {id: $id})-[r:TARGETS]->() DELETE r")
                .map_err(|e| Error::Ladybug(e.to_string()))?;
            conn.execute(&mut del, vec![("id", Value::String(row[0].clone()))])
                .map_err(|e| Error::Ladybug(e.to_string()))?;
        }
        for row in &prop_rows {
            if row.len() < 3 || !graph_in_scope(scope, &row[2]) {
                continue;
            }
            let mut del = conn
                .prepare("MATCH (p:ShaclProperty {id: $id})-[r:ON_PROPERTY]->() DELETE r")
                .map_err(|e| Error::Ladybug(e.to_string()))?;
            conn.execute(&mut del, vec![("id", Value::String(row[0].clone()))])
                .map_err(|e| Error::Ladybug(e.to_string()))?;
        }
        let mut count = 0usize;
        // build class/property lookup by iri within scope
        let mut class_stmt = conn
            .prepare("MATCH (c:OntologyClass) RETURN c.id, c.iri")
            .map_err(|e| Error::Ladybug(e.to_string()))?;
        let class_rows = collect_string_rows(
            conn.execute(&mut class_stmt, vec![])
                .map_err(|e| Error::Ladybug(e.to_string()))?,
        )?;
        let mut prop_stmt = conn
            .prepare("MATCH (o:OntologyProperty) RETURN o.id, o.iri")
            .map_err(|e| Error::Ladybug(e.to_string()))?;
        let onto_prop_rows = collect_string_rows(
            conn.execute(&mut prop_stmt, vec![])
                .map_err(|e| Error::Ladybug(e.to_string()))?,
        )?;
        let mut classes_by_iri: std::collections::BTreeMap<String, Vec<String>> =
            std::collections::BTreeMap::new();
        for row in &class_rows {
            if row.len() < 2 || !content_id_in_scope(scope, &row[0]) {
                continue;
            }
            classes_by_iri
                .entry(row[1].clone())
                .or_default()
                .push(row[0].clone());
        }
        let mut props_by_iri: std::collections::BTreeMap<String, Vec<String>> =
            std::collections::BTreeMap::new();
        for row in &onto_prop_rows {
            if row.len() < 2 || !content_id_in_scope(scope, &row[0]) {
                continue;
            }
            props_by_iri
                .entry(row[1].clone())
                .or_default()
                .push(row[0].clone());
        }
        for row in &shape_rows {
            if row.len() < 3 || !graph_in_scope(scope, &row[2]) {
                continue;
            }
            let iris: Vec<String> = serde_json::from_str(&row[1]).map_err(|e| {
                Error::Other(format!(
                    "corrupt stored targetClasses on shape '{}': {e}",
                    row[0]
                ))
            })?;
            for iri in iris {
                if let Some(cids) = classes_by_iri.get(&iri) {
                    for cid in cids {
                        let mut mk = conn.prepare("MATCH (s:ShaclShape) WHERE s.id = $shape MATCH (c:OntologyClass) WHERE c.id = $cid CREATE (s)-[:TARGETS]->(c)").map_err(|e| Error::Ladybug(e.to_string()))?;
                        conn.execute(
                            &mut mk,
                            vec![
                                ("shape", Value::String(row[0].clone())),
                                ("cid", Value::String(cid.clone())),
                            ],
                        )
                        .map_err(|e| Error::Ladybug(e.to_string()))?;
                        count += 1;
                    }
                }
            }
        }
        for row in &prop_rows {
            if row.len() < 3 || !graph_in_scope(scope, &row[2]) {
                continue;
            }
            let path = &row[1];
            let iri = path.strip_prefix('^').unwrap_or(path);
            if !iri.contains("://") {
                continue;
            }
            if let Some(pids) = props_by_iri.get(iri) {
                for pid in pids {
                    let mut mk = conn.prepare("MATCH (p:ShaclProperty) WHERE p.id = $prop MATCH (o:OntologyProperty) WHERE o.id = $oid CREATE (p)-[:ON_PROPERTY]->(o)").map_err(|e| Error::Ladybug(e.to_string()))?;
                    conn.execute(
                        &mut mk,
                        vec![
                            ("prop", Value::String(row[0].clone())),
                            ("oid", Value::String(pid.clone())),
                        ],
                    )
                    .map_err(|e| Error::Ladybug(e.to_string()))?;
                    count += 1;
                }
            }
        }
        Ok(count)
    }

    pub fn ensure_managed_namespace_table_on(&self, conn: &Connection<'_>) -> Result<()> {
        Self::create_ignoring_exists(
            conn,
            "CREATE NODE TABLE ManagedNamespace(\
                id STRING PRIMARY KEY, namespaceScope STRING, iri STRING, prefix STRING, \
                sourceGraphs STRING, termCount INT64, triples INT64)",
        )?;
        Ok(())
    }

    pub fn upsert_managed_namespace_on(
        &self,
        conn: &Connection<'_>,
        scope: &NamespaceProjectionScope,
        info: &NamespaceInfo,
    ) -> Result<()> {
        let id = managed_namespace_row_id(scope, &info.iri);
        let mut del = conn
            .prepare("MATCH (n:ManagedNamespace) WHERE n.id = $id DETACH DELETE n")
            .map_err(|e| Error::Ladybug(e.to_string()))?;
        conn.execute(&mut del, vec![("id", Value::String(id.clone()))])
            .map_err(|e| Error::Ladybug(e.to_string()))?;
        let mut create = conn
            .prepare(
                "CREATE (:ManagedNamespace {id: $id, namespaceScope: $scope, iri: $iri, prefix: $prefix, sourceGraphs: $graphs, termCount: $count, triples: $triples})",
            )
            .map_err(|e| Error::Ladybug(e.to_string()))?;
        conn.execute(
            &mut create,
            vec![
                ("id", Value::String(id)),
                ("scope", Value::String(scope.namespace_key.clone())),
                ("iri", Value::String(info.iri.clone())),
                ("prefix", Value::String(info.prefix.clone())),
                (
                    "graphs",
                    Value::String(serde_json::to_string(&info.graphs)?),
                ),
                ("count", Value::Int64(info.terms as i64)),
                ("triples", Value::Int64(info.triples as i64)),
            ],
        )
        .map_err(|e| Error::Ladybug(e.to_string()))?;
        Ok(())
    }

    pub fn list_managed_namespaces_on(
        &self,
        conn: &Connection<'_>,
        scope: &NamespaceProjectionScope,
    ) -> Result<Vec<NamespaceInfo>> {
        let mut stmt = conn
            .prepare(
                "MATCH (n:ManagedNamespace) WHERE n.namespaceScope = $scope RETURN n.iri, n.prefix, n.sourceGraphs, n.termCount, n.triples ORDER BY n.prefix",
            )
            .map_err(|e| Error::Ladybug(e.to_string()))?;
        let result = conn
            .execute(
                &mut stmt,
                vec![("scope", Value::String(scope.namespace_key.clone()))],
            )
            .map_err(|e| Error::Ladybug(e.to_string()))?;
        let mut out = Vec::new();
        for row in result {
            let row = row.row_result().map_err(Error::Ladybug)?;
            if row.len() < 5 {
                continue;
            }
            let graphs: Vec<String> =
                serde_json::from_str(&value_string(&row, 2)?).map_err(|e| {
                    Error::Other(format!(
                        "corrupt stored sourceGraphs on managed namespace '{}': {e}",
                        value_string(&row, 0).unwrap_or_default()
                    ))
                })?;
            out.push(NamespaceInfo {
                iri: value_string(&row, 0)?,
                prefix: value_string(&row, 1)?,
                graphs,
                terms: value_string(&row, 3)?.parse().unwrap_or(0),
                triples: value_string(&row, 4)?.parse().unwrap_or(0),
            });
        }
        Ok(out)
    }

    pub fn existing_ids_scoped_on(
        &self,
        conn: &Connection<'_>,
        table: &str,
        scope: &NamespaceProjectionScope,
    ) -> Result<std::collections::BTreeSet<String>> {
        let mut out = std::collections::BTreeSet::new();
        let mut stmt = conn
            .prepare(&format!("MATCH (n:{table}) RETURN n.id"))
            .map_err(|e| Error::Ladybug(e.to_string()))?;
        let result = conn
            .execute(&mut stmt, vec![])
            .map_err(|e| Error::Ladybug(e.to_string()))?;
        for row in result {
            let row = row.row_result().map_err(Error::Ladybug)?;
            let id = value_string(&row, 0)?;
            if content_id_in_scope(scope, &id) {
                out.insert(id);
            }
        }
        Ok(out)
    }

    pub fn clear_content_projection_on(
        &self,
        conn: &Connection<'_>,
        graph: &GraphName,
        scope: &NamespaceProjectionScope,
    ) -> Result<()> {
        let glabel = graph_label(graph);
        let ss = storage_scope_for_graph(scope, &glabel);
        let id_prefix = format!("{ss}\x1f{glabel}\x1f");
        for table in [
            "OntologyClass",
            "OntologyProperty",
            "ShaclShape",
            "ShaclProperty",
        ] {
            let mut stmt = conn
                .prepare(&format!(
                    "MATCH (n:{table}) WHERE n.graph = $graph AND n.id STARTS WITH $prefix DETACH DELETE n"
                ))
                .map_err(|e| Error::Ladybug(e.to_string()))?;
            conn.execute(
                &mut stmt,
                vec![
                    ("graph", Value::String(glabel.clone())),
                    ("prefix", Value::String(id_prefix.clone())),
                ],
            )
            .map_err(|e| Error::Ladybug(e.to_string()))?;
        }
        Ok(())
    }

    #[allow(clippy::collapsible_if)] // the RDFS_COMMENT arms must not be collapsed (see below)
    pub fn project_ontology_on(
        &self,
        conn: &Connection<'_>,
        graph: &GraphName,
        triples: &[oxrdf::Triple],
        scope: &NamespaceProjectionScope,
    ) -> Result<(usize, usize, usize)> {
        self.clear_content_projection_on(conn, graph, scope)?;
        let glabel = graph_label(graph);
        let mut classes: std::collections::BTreeMap<String, (String, String)> =
            std::collections::BTreeMap::new();
        let mut props: std::collections::BTreeMap<String, (String, String, String)> =
            std::collections::BTreeMap::new();
        let mut datatypes: std::collections::BTreeMap<String, std::collections::BTreeSet<String>> =
            std::collections::BTreeMap::new();
        for t in triples {
            let Some(s) = subj_iri(t) else {
                continue;
            };
            if t.predicate.as_str() != RDF_TYPE {
                continue;
            }
            let Some(o) = iri_of(&t.object) else {
                continue;
            };
            match o.as_str() {
                RDFS_CLASS | OWL_CLASS => {
                    classes.entry(s).or_default();
                }
                OWL_OBJECT_PROPERTY => set_kind(&mut props, s, "object"),
                OWL_DATATYPE_PROPERTY => set_kind(&mut props, s, "datatype"),
                OWL_ANNOTATION_PROPERTY => set_kind(&mut props, s, "annotation"),
                RDF_PROPERTY => set_kind(&mut props, s, "property"),
                _ => {}
            }
        }
        for t in triples {
            let (p, o) = (t.predicate.as_str(), &t.object);
            if p != RDFS_LABEL && p != RDFS_COMMENT {
                continue;
            }
            let (Some(s), Some(v)) = (subj_iri(t), literal_of(o)) else {
                continue;
            };
            if p == RDFS_LABEL {
                if let Some(c) = classes.get_mut(&s) {
                    if c.0.is_empty() {
                        c.0 = v;
                    }
                } else if let Some(pr) = props.get_mut(&s)
                    && pr.1.is_empty()
                {
                    pr.1 = v;
                }
            } else if let Some(c) = classes.get_mut(&s) {
                // A punned IRI that is a class owns the comment slot even when
                // it already holds one: its second rdfs:comment is dropped,
                // never handed to the property. Folding this test into the
                // `else if` condition above makes the class arm fail and fall
                // through to the property arm, so the nesting stays and
                // `clippy::collapsible_if` is allowed on this function.
                if c.1.is_empty() {
                    c.1 = v;
                }
            } else if let Some(pr) = props.get_mut(&s) {
                if pr.2.is_empty() {
                    pr.2 = v;
                }
            }
        }
        let mut subclass = Vec::new();
        let mut equiv = Vec::new();
        let mut domain = Vec::new();
        let mut range = Vec::new();
        for t in triples {
            let (Some(s), p) = (subj_iri(t), t.predicate.as_str()) else {
                continue;
            };
            let is_edge = matches!(
                p,
                OWL_SUBCLASS_OF
                    | OWL_EQUIVALENT_CLASS
                    | RDFS_DOMAIN
                    | RDFS_RANGE
                    | SDO_DOMAIN_INCLUDES
                    | SDO_RANGE_INCLUDES
            );
            if !is_edge {
                continue;
            }
            let Some(o) = iri_of(&t.object) else {
                continue;
            };
            match p {
                OWL_SUBCLASS_OF => subclass.push((s, o)),
                OWL_EQUIVALENT_CLASS => equiv.push((s, o)),
                RDFS_DOMAIN | SDO_DOMAIN_INCLUDES => domain.push((s, o)),
                _ if o.starts_with(XSD_NS) => {
                    datatypes.entry(s).or_default().insert(o);
                }
                _ => range.push((s, o)),
            }
        }
        let mut have_classes = self.existing_ids_scoped_on(conn, "OntologyClass", scope)?;
        let mut have_props = self.existing_ids_scoped_on(conn, "OntologyProperty", scope)?;
        let mut class_inserts: Vec<Vec<Value>> = Vec::new();
        let mut class_rows: Vec<(String, String, String, String)> = classes
            .iter()
            .map(|(iri, (label, comment))| {
                (
                    managed_content_id(scope, &glabel, iri),
                    iri.clone(),
                    label.clone(),
                    comment.clone(),
                )
            })
            .collect();
        let class_known = |iri: &str, have: &std::collections::BTreeSet<String>| {
            let own = managed_content_id(scope, &glabel, iri);
            have.contains(&own)
                || have
                    .iter()
                    .any(|id| strip_managed_content_id(id).ends_with(&format!("\x1f{iri}")))
        };
        let mut stubs: Vec<String> = subclass
            .iter()
            .flat_map(|(a, b)| [a.clone(), b.clone()])
            .chain(equiv.iter().flat_map(|(a, b)| [a.clone(), b.clone()]))
            .chain(domain.iter().map(|(_, b)| b.clone()))
            .chain(range.iter().map(|(_, b)| b.clone()))
            .collect();
        stubs.sort();
        stubs.dedup();
        for iri in stubs {
            if classes.contains_key(&iri) || class_known(&iri, &have_classes) {
                continue;
            }
            class_rows.push((
                managed_content_id(scope, &glabel, &iri),
                iri,
                String::new(),
                String::new(),
            ));
        }
        for (id, iri, label, comment) in class_rows {
            if have_classes.insert(id.clone()) {
                class_inserts.push(vec![
                    Value::String(id),
                    Value::String(iri.clone()),
                    Value::String(label),
                    Value::String(comment),
                    Value::String(namespace_of(&iri)),
                    Value::String(glabel.clone()),
                ]);
            }
        }
        Self::batch_insert_nodes(
            conn,
            "OntologyClass",
            &["id", "iri", "label", "comment", "namespace", "graph"],
            class_inserts,
        )?;
        let class_nodes = have_classes
            .iter()
            .filter(|id| {
                id.starts_with(&format!(
                    "{}\x1f{glabel}\x1f",
                    storage_scope_for_graph(scope, &glabel)
                ))
            })
            .count();
        let mut prop_inserts: Vec<Vec<Value>> = Vec::new();
        for (iri, (kind, label, comment)) in &props {
            let id = managed_content_id(scope, &glabel, iri);
            if have_props.insert(id.clone()) {
                let dts = datatypes.get(iri).cloned().unwrap_or_default();
                prop_inserts.push(vec![
                    Value::String(id),
                    Value::String(iri.clone()),
                    Value::String(kind.clone()),
                    Value::String(label.clone()),
                    Value::String(comment.clone()),
                    Value::String(serde_json::to_string(&dts)?),
                    Value::String(namespace_of(iri)),
                    Value::String(glabel.clone()),
                ]);
            }
        }
        let mut pstubs: Vec<String> = domain
            .iter()
            .map(|(a, _)| a.clone())
            .chain(range.iter().map(|(a, _)| a.clone()))
            .chain(datatypes.keys().cloned())
            .collect();
        pstubs.sort();
        pstubs.dedup();
        for iri in pstubs {
            let id = managed_content_id(scope, &glabel, &iri);
            if props.contains_key(&iri)
                || have_props.contains(&id)
                || have_props.iter().any(|existing| {
                    strip_managed_content_id(existing).ends_with(&format!("\x1f{iri}"))
                })
            {
                continue;
            }
            let dts = datatypes.get(&iri).cloned().unwrap_or_default();
            if have_props.insert(id.clone()) {
                prop_inserts.push(vec![
                    Value::String(id),
                    Value::String(iri.clone()),
                    Value::String(String::new()),
                    Value::String(String::new()),
                    Value::String(String::new()),
                    Value::String(serde_json::to_string(&dts)?),
                    Value::String(namespace_of(&iri)),
                    Value::String(glabel.clone()),
                ]);
            }
        }
        Self::batch_insert_nodes(
            conn,
            "OntologyProperty",
            &[
                "id",
                "iri",
                "kind",
                "label",
                "comment",
                "rangeDatatypes",
                "namespace",
                "graph",
            ],
            prop_inserts,
        )?;
        let prop_nodes = have_props
            .iter()
            .filter(|id| {
                id.starts_with(&format!(
                    "{}\x1f{glabel}\x1f",
                    storage_scope_for_graph(scope, &glabel)
                ))
            })
            .count();
        let mut edges = 0;
        for (rel, from_table, to_table, pairs, from_pool, to_pool) in [
            (
                "SUBCLASS_OF",
                "OntologyClass",
                "OntologyClass",
                &subclass,
                &have_classes,
                &have_classes,
            ),
            (
                "EQUIVALENT_CLASS",
                "OntologyClass",
                "OntologyClass",
                &equiv,
                &have_classes,
                &have_classes,
            ),
            (
                "DOMAIN",
                "OntologyProperty",
                "OntologyClass",
                &domain,
                &have_props,
                &have_classes,
            ),
            (
                "RANGE",
                "OntologyProperty",
                "OntologyClass",
                &range,
                &have_props,
                &have_classes,
            ),
        ] {
            let mut resolved = Vec::new();
            for (a, b) in pairs {
                let from = if from_table == "OntologyProperty" {
                    resolve_property_scoped(from_pool, scope, &glabel, a)
                } else {
                    resolve_node_scoped(from_pool, scope, &glabel, a)
                };
                let to = resolve_node_scoped(to_pool, scope, &glabel, b);
                if let (Some(from), Some(to)) = (from, to) {
                    resolved.push((from, to));
                }
            }
            edges += Self::batch_insert_rels(conn, rel, from_table, to_table, &resolved)?;
        }
        Ok((class_nodes, prop_nodes, edges))
    }

    pub fn ingest_quads_on(
        &self,
        conn: &Connection<'_>,
        items: &[(String, oxrdf::Triple)],
        scope: &NamespaceProjectionScope,
    ) -> Result<usize> {
        let mut seen = BTreeSet::new();
        let mut triples: Vec<(String, oxrdf::Triple)> = Vec::new();
        for (graph, t) in items {
            let key = (
                graph.clone(),
                t.subject.to_string(),
                t.predicate.to_string(),
                t.object.to_string(),
            );
            if seen.insert(key) {
                triples.push((graph.clone(), t.clone()));
            }
        }
        if triples.is_empty() {
            return Ok(0);
        }
        let mut have: BTreeSet<String> = {
            let mut stmt = conn
                .prepare("MATCH (n:RdfNode) RETURN n.id")
                .map_err(|e| Error::Ladybug(e.to_string()))?;
            let result = conn
                .execute(&mut stmt, vec![])
                .map_err(|e| Error::Ladybug(e.to_string()))?;
            collect_string_rows(result)?
                .into_iter()
                .filter_map(|r| r.into_iter().next())
                .collect()
        };
        let mut node_rows: Vec<Vec<Value>> = Vec::new();
        let mut rel_keys: Vec<(String, String, String, String, String)> = Vec::new();
        for (graph, t) in &triples {
            let (sid, srow) = Self::node_row_scoped(&t.subject.clone().into(), scope, graph);
            let (oid, orow) = Self::node_row_scoped(&t.object, scope, graph);
            if have.insert(sid.clone()) {
                node_rows.push(srow);
            }
            if have.insert(oid.clone()) {
                node_rows.push(orow);
            }
            let pred = t.predicate.as_str().to_owned();
            let ns = match &t.subject {
                oxrdf::NamedOrBlankNode::NamedNode(n) => namespace_of(n.as_str()),
                _ => String::new(),
            };
            rel_keys.push((sid, oid, pred, graph.clone(), ns));
        }
        let graphs: BTreeSet<String> = rel_keys.iter().map(|(_, _, _, g, _)| g.clone()).collect();
        let mut next: std::collections::BTreeMap<String, i64> = std::collections::BTreeMap::new();
        for g in &graphs {
            let mut stmt = conn
                .prepare("MATCH ()-[r:Statement]->() WHERE r.graph = $graph RETURN max(r.ord)")
                .map_err(|e| Error::Ladybug(e.to_string()))?;
            let result = conn
                .execute(&mut stmt, vec![("graph", Value::String(g.clone()))])
                .map_err(|e| Error::Ladybug(e.to_string()))?;
            let max: i64 = collect_string_rows(result)?
                .first()
                .and_then(|r| r.first())
                .and_then(|v| v.parse().ok())
                .unwrap_or(-1);
            next.insert(g.clone(), max + 1);
        }
        let mut have_rels = BTreeSet::new();
        for g in &graphs {
            let mut stmt = conn
                .prepare(
                    "MATCH (a:RdfNode)-[r:Statement]->(b:RdfNode) WHERE r.graph = $graph RETURN a.id, r.predicate, b.id",
                )
                .map_err(|e| Error::Ladybug(e.to_string()))?;
            let result = conn
                .execute(&mut stmt, vec![("graph", Value::String(g.clone()))])
                .map_err(|e| Error::Ladybug(e.to_string()))?;
            for row in collect_string_rows(result)? {
                if row.len() == 3 {
                    have_rels.insert((row[0].clone(), row[1].clone(), row[2].clone(), g.clone()));
                }
            }
        }
        Self::batch_insert_nodes(
            conn,
            "RdfNode",
            &["id", "kind", "value", "datatype", "lang", "namespace"],
            node_rows,
        )?;
        let mut rel_rows: Vec<(String, String, String, String, String, i64)> = Vec::new();
        for (from, to, pred, graph, ns) in rel_keys {
            if !have_rels.insert((from.clone(), pred.clone(), to.clone(), graph.clone())) {
                continue;
            }
            let ord = next.entry(graph.clone()).or_insert(0);
            rel_rows.push((from, to, pred, graph, ns, *ord));
            *ord += 1;
        }
        Self::batch_insert_statements_on(conn, &rel_rows)?;
        Ok(rel_rows.len())
    }

    fn node_row_scoped(
        term: &oxrdf::Term,
        scope: &NamespaceProjectionScope,
        graph_token: &str,
    ) -> (String, Vec<Value>) {
        match term {
            oxrdf::Term::NamedNode(n) => {
                let iri = n.as_str().to_owned();
                (
                    format!("<{iri}>"),
                    vec![
                        Value::String(format!("<{iri}>")),
                        Value::String("iri".to_owned()),
                        Value::String(iri.clone()),
                        Value::String(String::new()),
                        Value::String(String::new()),
                        Value::String(namespace_of(&iri)),
                    ],
                )
            }
            oxrdf::Term::BlankNode(b) => {
                let label = b.as_str().to_owned();
                let id = managed_blank_node_id(scope, graph_token, &label);
                (
                    id.clone(),
                    vec![
                        Value::String(id),
                        Value::String("blank".to_owned()),
                        Value::String(label),
                        Value::String(String::new()),
                        Value::String(String::new()),
                        Value::String(String::new()),
                    ],
                )
            }
            oxrdf::Term::Literal(l) => {
                let id = l.to_string();
                (
                    id.clone(),
                    vec![
                        Value::String(id),
                        Value::String("literal".to_owned()),
                        Value::String(l.value().to_owned()),
                        Value::String(l.datatype().as_str().to_owned()),
                        Value::String(l.language().unwrap_or_default().to_owned()),
                        Value::String(String::new()),
                    ],
                )
            }
            oxrdf::Term::Triple(t) => {
                let id = t.to_string();
                (
                    id.clone(),
                    vec![
                        Value::String(id),
                        Value::String("triple".to_owned()),
                        Value::String(t.to_string()),
                        Value::String(String::new()),
                        Value::String(String::new()),
                        Value::String(String::new()),
                    ],
                )
            }
        }
    }

    pub fn read_triples_on(
        &self,
        conn: &Connection<'_>,
        graph: &str,
        _scope: &NamespaceProjectionScope,
    ) -> Result<Vec<TripleRow>> {
        let mut stmt = conn
            .prepare(
                "MATCH (a:RdfNode)-[r:Statement]->(b:RdfNode) WHERE r.graph = $graph RETURN a.id, r.predicate, b.id, b.value, r.namespace, r.graph ORDER BY r.ord",
            )
            .map_err(|e| Error::Ladybug(e.to_string()))?;
        let result = conn
            .execute(&mut stmt, vec![("graph", Value::String(graph.to_owned()))])
            .map_err(|e| Error::Ladybug(e.to_string()))?;
        let mut out = Vec::new();
        for row in collect_string_rows(result)? {
            if row.len() < 6 {
                continue;
            }
            out.push(TripleRow {
                graph: graph.to_owned(),
                subject: strip_managed_rdf_node_id(&row[0]),
                predicate: format!("<{}>", row[1]),
                object: strip_managed_rdf_node_id(&row[2]),
                lex: row[3].clone(),
                namespace: row[4].clone(),
            });
        }
        Ok(out)
    }

    pub fn delete_graph_triples_on(
        &self,
        conn: &Connection<'_>,
        graph: &str,
        scope: &NamespaceProjectionScope,
    ) -> Result<()> {
        // delete only statements for graph within scope context (graph token already scoped by caller)
        let mut stmt = conn
            .prepare("MATCH ()-[r:Statement]->() WHERE r.graph = $graph DELETE r")
            .map_err(|e| Error::Ladybug(e.to_string()))?;
        conn.execute(&mut stmt, vec![("graph", Value::String(graph.to_owned()))])
            .map_err(|e| Error::Ladybug(e.to_string()))?;
        // scope-aware orphan cleanup: only delete RdfNodes that are in scope (or legacy blank nodes?) and have no edges
        // We must not delete nodes referenced by another in-scope graph; global NOT (n)--() is safe for that.
        // But we also must not delete out-of-scope nodes. Restrict to nodes that belong to this scope/graph encoding or legacy nodes with no refs.
        // Managed blank nodes carry scope+graph token in id; only delete those with no refs.
        // Named/literal nodes are shared; delete only when unreferenced globally.
        let mut q = conn
            .prepare("MATCH (n:RdfNode) WHERE NOT (n)--() RETURN n.id")
            .map_err(|e| Error::Ladybug(e.to_string()))?;
        let result = conn
            .execute(&mut q, vec![])
            .map_err(|e| Error::Ladybug(e.to_string()))?;
        for row in collect_string_rows(result)? {
            if row.is_empty() {
                continue;
            }
            let id = &row[0];
            let dominated = if id.contains("\x1f_:") {
                // managed blank node: only delete if it belongs to this scope
                let prefix = &id[..id.rfind("\x1f_:").unwrap()];
                let mut parts = prefix.splitn(2, '\x1f');
                let ss = parts.next().unwrap_or("");
                ss == scope.namespace_key || (ss == "_embedded" && graph_in_scope(scope, graph))
            } else {
                // shared/global node (IRI/literal/legacy blank): safe to delete if unreferenced
                true
            };
            if dominated {
                let mut del = conn
                    .prepare("MATCH (n:RdfNode) WHERE n.id = $id DELETE n")
                    .map_err(|e| Error::Ladybug(e.to_string()))?;
                conn.execute(&mut del, vec![("id", Value::String(id.clone()))])
                    .map_err(|e| Error::Ladybug(e.to_string()))?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_migrates_pre_namespace_tables() {
        let store = LadybugSchemaStore::open_in_memory().unwrap();
        // Downgrade to the legacy schema: drop rels, then nodes, and recreate the
        // node tables without the `namespace` column; then fill them the old way.
        let conn = store.connection().unwrap();
        for rel in [
            "SUBCLASS_OF",
            "EQUIVALENT_CLASS",
            "DOMAIN",
            "RANGE",
            "HAS_CONSTRAINT",
            "TARGETS",
            "ON_PROPERTY",
        ] {
            conn.query(&format!("DROP TABLE {rel}")).unwrap();
        }
        for table in [
            "OntologyClass",
            "OntologyProperty",
            "ShaclShape",
            "ShaclProperty",
        ] {
            conn.query(&format!("DROP TABLE {table}")).unwrap();
        }
        for (table, cols) in [
            (
                "OntologyClass",
                vec![
                    "id STRING PRIMARY KEY",
                    "iri STRING",
                    "label STRING",
                    "comment STRING",
                    "graph STRING",
                ],
            ),
            (
                "OntologyProperty",
                vec![
                    "id STRING PRIMARY KEY",
                    "iri STRING",
                    "kind STRING",
                    "label STRING",
                    "comment STRING",
                    "rangeDatatypes STRING",
                    "graph STRING",
                ],
            ),
        ] {
            conn.query(&format!("CREATE NODE TABLE {table}({})", cols.join(", ")))
                .unwrap();
        }
        store
            .cypher("CREATE (:OntologyClass {id: 'g\u{1f}http://ex.org/C1', iri: 'http://ex.org/C1', label: '', comment: '', graph: 'g'})")
            .unwrap();
        store
            .cypher("CREATE (:OntologyClass {id: 'g\u{1f}http://ex.org/C2', iri: 'http://ex.org/C2', label: '', comment: '', graph: 'g'})")
            .unwrap();
        store
            .cypher("CREATE (:OntologyProperty {id: 'g\u{1f}http://ex.org/p', iri: 'http://ex.org/p', kind: 'object', label: '', comment: '', rangeDatatypes: '[]', graph: 'g'})")
            .unwrap();
        // Reopening (ensure) must ALTER the tables, backfill namespaces, and refresh
        // the inventory — without touching existing rows.
        store.ensure_table().unwrap();
        assert_eq!(
            store
                .cypher("MATCH (c:OntologyClass) RETURN c.iri, c.namespace ORDER BY c.iri")
                .unwrap(),
            vec![
                vec!["http://ex.org/C1".to_owned(), "http://ex.org/".to_owned()],
                vec!["http://ex.org/C2".to_owned(), "http://ex.org/".to_owned()],
            ]
        );
        assert_eq!(
            store
                .cypher("MATCH (p:OntologyProperty) RETURN p.namespace")
                .unwrap(),
            vec![vec!["http://ex.org/".to_owned()]]
        );
        let ns = store.list_namespaces().unwrap();
        assert_eq!(ns.len(), 1);
        assert_eq!(ns[0].iri, "http://ex.org/");
        assert_eq!(ns[0].prefix, "ex");
        assert_eq!(ns[0].terms, 3);
        // Second run is a no-op.
        store.ensure_table().unwrap();
        assert_eq!(store.list_namespaces().unwrap().len(), 1);
    }

    #[test]
    fn backfill_repairs_nodes_without_a_namespace() {
        let store = LadybugSchemaStore::open_in_memory().unwrap();
        // As written by projections predating namespaces: no namespace property.
        store
            .cypher(
                "CREATE (:OntologyClass {id: 'g\u{1f}http://ex.org/C', iri: 'http://ex.org/C', \
                 label: '', comment: '', graph: 'g'})",
            )
            .unwrap();
        assert_eq!(store.refresh_namespaces().unwrap(), 1);
        let ns = store.list_namespaces().unwrap();
        assert_eq!(ns.len(), 1);
        assert_eq!(ns[0].iri, "http://ex.org/");
        assert_eq!(ns[0].prefix, "ex");
        assert_eq!(ns[0].terms, 1);
    }

    fn entry(graph: &str, role: SchemaRole) -> SchemaGraph {
        let mut e = SchemaGraph::new(GraphName::NamedNode(NamedNode::new(graph).unwrap()), role);
        e.applies_to = vec![GraphName::NamedNode(
            NamedNode::new("https://ex.org/data").unwrap(),
        )];
        e.version = Some("v1".into());
        e.sha256 = Some("a".repeat(64));
        e.imports = vec![NamedNode::new("https://ex.org/base").unwrap()];
        e.loaded_at = Some("2026-01-01T00:00:00Z".into());
        e
    }

    #[test]
    fn triples_live_as_nodes_and_edges() {
        use oxrdf::{Literal, NamedNode};
        let store = LadybugSchemaStore::open_in_memory().unwrap();
        let g = "<https://ex.org/g>".to_owned();
        let alice = oxrdf::Triple {
            subject: NamedNode::new("https://example.org/people/alice")
                .unwrap()
                .into(),
            predicate: NamedNode::new("http://schema.org/email").unwrap(),
            object: Literal::new_simple_literal("a\"l\nice@ex.example").into(),
        };
        let n = store
            .ingest_quads(&[(g.clone(), alice.clone()), (g.clone(), alice.clone())])
            .unwrap();
        // The duplicate triple ingests once: RDF is a set.
        assert_eq!(n, 1);
        assert_eq!(store.count_triples(Some(&g)).unwrap(), 1);
        assert_eq!(store.count_triples(None).unwrap(), 1);
        // Subject and literal object are nodes; the predicate is a rel.
        assert_eq!(
            store
                .cypher("MATCH (n:RdfNode) RETURN n.kind ORDER BY n.kind")
                .unwrap(),
            vec![vec!["iri".to_owned()], vec!["literal".to_owned()]]
        );
        let rows = store.read_triples(&g).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].subject, "<https://example.org/people/alice>");
        assert_eq!(rows[0].predicate, "<http://schema.org/email>");
        assert_eq!(rows[0].object, "\"a\\\"l\\nice@ex.example\"");
        assert_eq!(rows[0].lex, "a\"l\nice@ex.example");
        assert_eq!(rows[0].namespace, "https://example.org/people/");
        // Appending the same triples again inserts nothing.
        assert_eq!(store.ingest_quads(&[(g.clone(), alice)]).unwrap(), 0);
        // Deleting the graph removes its rels and orphans its nodes.
        store.delete_graph_triples(&g).unwrap();
        assert_eq!(store.count_triples(None).unwrap(), 0);
        assert_eq!(
            store.cypher("MATCH (n:RdfNode) RETURN count(n)").unwrap(),
            vec![vec!["0".to_owned()]]
        );
    }

    #[test]
    fn roundtrip_in_memory() {
        let store = LadybugSchemaStore::open_in_memory().unwrap();
        assert_eq!(
            store.cypher("MATCH (e:SchemaEntry) RETURN e.id").unwrap(),
            Vec::<Vec<String>>::new()
        );
        let mut entries = vec![
            entry("https://ex.org/onto", SchemaRole::Ontology),
            entry("https://ex.org/shapes", SchemaRole::Shacl),
        ];
        // An empty applies-to (every graph) and a second role on one graph both survive.
        entries[1].applies_to.clear();
        entries.push(SchemaGraph::new(
            entries[0].graph.clone(),
            SchemaRole::Shacl,
        ));
        store.save_entries(&entries).unwrap();
        let back = store.load_entries().unwrap();
        assert_eq!(back.len(), 3);
        assert!(back.contains(&entries[0]));
        assert!(
            back.iter()
                .any(|e| e.graph.to_string() == "<https://ex.org/shapes>"
                    && e.role == SchemaRole::Shacl
                    && e.applies_to.is_empty())
        );
        // The default graph round-trips through its label.
        let mut d = SchemaGraph::new(GraphName::DefaultGraph, SchemaRole::Ontology);
        d.applies_to = vec![GraphName::DefaultGraph];
        store.save_entries(std::slice::from_ref(&d)).unwrap();
        assert!(store.load_entries().unwrap().contains(&d));
        // Re-saving a graph replaces its roles' nodes rather than duplicating them.
        let n = store.load_entries().unwrap().len();
        store
            .save_entries(std::slice::from_ref(&entries[0]))
            .unwrap();
        assert_eq!(store.load_entries().unwrap().len(), n);
        // Removal drops every role of the graph.
        store.remove_graph(&entries[0].graph).unwrap();
        let back = store.load_entries().unwrap();
        assert!(!back.iter().any(|e| e.graph == entries[0].graph));
        store.clear().unwrap();
        assert!(store.load_entries().unwrap().is_empty());
    }

    #[test]
    fn relink_shapes_surfaces_corrupt_target_classes_json() {
        let store = LadybugSchemaStore::open_in_memory().unwrap();
        store
            .cypher("CREATE (:ShaclShape {id: 's1', targetClasses: 'not-json'})")
            .unwrap();
        let err = store.relink_shapes().unwrap_err();
        assert!(
            matches!(err, Error::Other(_) | Error::Json(_)),
            "expected a typed JSON/storage error, got {err:?}"
        );
    }

    #[test]
    fn list_namespaces_surfaces_corrupt_source_graphs_json() {
        let store = LadybugSchemaStore::open_in_memory().unwrap();
        store
            .cypher("CREATE (:Namespace {iri: 'http://ex.org/', prefix: 'ex', sourceGraphs: 'not-json', termCount: 1, triples: 1})")
            .unwrap();
        let err = store.list_namespaces().unwrap_err();
        assert!(
            matches!(err, Error::Other(_) | Error::Json(_)),
            "expected a typed JSON/storage error, got {err:?}"
        );
    }

    #[test]
    fn copy_csv_escapes_single_quote_in_staging_path() {
        // A `'` in the staging directory must be backslash-escaped in the COPY literal;
        // with a raw quote the Cypher string terminates early and the COPY fails.
        static TMP_GUARD: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _g = TMP_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let store = LadybugSchemaStore::open_in_memory().unwrap();
        let root = std::env::temp_dir().join(format!("ontobug-quote-'-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let old = std::env::var_os("TMPDIR");
        unsafe { std::env::set_var("TMPDIR", &root) };
        let result = {
            let g = "<https://ex.org/g>".to_owned();
            let t = oxrdf::Triple {
                subject: oxrdf::NamedNode::new("https://ex.org/s").unwrap().into(),
                predicate: oxrdf::NamedNode::new("https://ex.org/p").unwrap(),
                object: oxrdf::Literal::new_simple_literal("v").into(),
            };
            store.ingest_quads(&[(g, t)])
        };
        if let Some(v) = old {
            unsafe { std::env::set_var("TMPDIR", v) };
        } else {
            unsafe { std::env::remove_var("TMPDIR") };
        }
        result.unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn write_copy_csv_creates_exclusive_directory_and_cleans_up() {
        let (a_dir, a_path) =
            LadybugSchemaStore::write_copy_csv(&["h"], &[vec!["v".into()]]).unwrap();
        let (b_dir, b_path) =
            LadybugSchemaStore::write_copy_csv(&["h"], &[vec!["v".into()]]).unwrap();
        assert_ne!(
            a_dir.path(),
            b_dir.path(),
            "each call must get a fresh directory"
        );
        assert_ne!(a_path, b_path);
        for d in [&a_dir, &b_dir] {
            let m = std::fs::symlink_metadata(d.path()).unwrap();
            assert!(m.is_dir(), "staging path must be a real directory");
            assert!(
                !m.file_type().is_symlink(),
                "staging path must not be a symlink"
            );
        }
        assert_eq!(std::fs::read_to_string(&a_path).unwrap(), "\"h\"\n\"v\"\n");
        drop(a_dir);
        assert!(
            !a_path.exists(),
            "TempDir drop must remove the staging directory"
        );
    }

    #[test]
    fn write_copy_csv_never_follows_a_planted_symlink() {
        static TMP_GUARD: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _g = TMP_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let root = std::env::temp_dir().join(format!("ontobug-plant-root-{}", std::process::id()));
        let target =
            std::env::temp_dir().join(format!("ontobug-plant-target-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&target);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&target).unwrap();
        let planted = root.join(format!("ontobug-copy-{}-0", std::process::id()));
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, &planted).unwrap();

        let old = std::env::var_os("TMPDIR");
        unsafe { std::env::set_var("TMPDIR", &root) };
        let (dir, path) = LadybugSchemaStore::write_copy_csv(&["h"], &[vec!["v".into()]]).unwrap();
        if let Some(v) = old {
            unsafe { std::env::set_var("TMPDIR", v) };
        } else {
            unsafe { std::env::remove_var("TMPDIR") };
        }

        assert_ne!(dir.path(), planted.as_path());
        assert!(path.starts_with(dir.path()));
        assert!(
            !target.join("copy.csv").exists(),
            "must not write through a pre-planted symlink"
        );
        drop(dir);
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&target);
    }

    #[test]
    fn copy_csv_statement_escapes_apostrophe_in_staging_path() {
        let stmt = LadybugSchemaStore::copy_csv_statement(
            "RdfNode",
            Path::new("/tmp/O'Reilly/ontobug-copy-1/copy.csv"),
        );
        assert_eq!(
            stmt,
            "COPY RdfNode FROM '/tmp/O\\'Reilly/ontobug-copy-1/copy.csv' (HEADER true, PARALLEL=FALSE)"
        );
    }

    /// The pre-metadata `SchemaEntry` shape, as written by older ontobug versions.
    const LEGACY_SCHEMA_ENTRY_DDL: &str = "CREATE NODE TABLE SchemaEntry(\
        id STRING PRIMARY KEY, graph STRING, role STRING, ontologyIri STRING, \
        version STRING, sha256 STRING, active BOOLEAN, loadedAt STRING, \
        appliesTo STRING, imports STRING)";

    fn schema_entry_columns(conn: &Connection<'_>) -> BTreeSet<String> {
        conn.query("CALL table_info('SchemaEntry') RETURN *")
            .unwrap()
            .map(|row| {
                let row = row.row_result().unwrap();
                match row.get(1) {
                    Some(Value::String(name)) => name.clone(),
                    other => panic!("unexpected table_info row: {other:?}"),
                }
            })
            .collect()
    }

    fn downgrade_schema_entry_to_legacy(store: &LadybugSchemaStore) {
        let conn = store.connection().unwrap();
        conn.query("DROP TABLE SchemaEntry").unwrap();
        conn.query(LEGACY_SCHEMA_ENTRY_DDL).unwrap();
        assert!(!schema_entry_columns(&conn).contains("sourceKind"));
    }

    #[test]
    fn ensure_table_on_adds_schema_entry_source_columns_idempotently() {
        let store = LadybugSchemaStore::open_in_memory().unwrap();
        downgrade_schema_entry_to_legacy(&store);
        let conn = store.connection().unwrap();
        store.ensure_table_on(&conn).unwrap();
        // A second run must be a no-op, not an "already exists" failure.
        store.ensure_table_on(&conn).unwrap();
        let columns = schema_entry_columns(&conn);
        for column in ["sourceKind", "sourceId", "projectorVersion"] {
            assert!(columns.contains(column), "missing {column}: {columns:?}");
        }
    }

    #[test]
    fn schema_entry_round_trips_source_kind_source_id_projector_version() {
        let store = LadybugSchemaStore::open_in_memory().unwrap();
        let entry = SchemaGraph::new(
            GraphName::NamedNode(NamedNode::new("https://ex.org/managed").unwrap()),
            SchemaRole::Ontology,
        );
        let metadata = SchemaEntryMetadata {
            source_kind: Some("ontology_memory".into()),
            source_id: Some("memory-42".into()),
            projector_version: Some(PROJECTOR_VERSION.into()),
        };
        store.upsert_with_metadata(&entry, &metadata).unwrap();
        assert_eq!(
            store.load_entries_with_metadata().unwrap(),
            vec![(entry, metadata)]
        );
    }

    #[test]
    fn schema_entry_legacy_rows_default_source_metadata() {
        let store = LadybugSchemaStore::open_in_memory().unwrap();
        downgrade_schema_entry_to_legacy(&store);
        store
            .cypher(
                "CREATE (:SchemaEntry {id: 'https://ex.org/legacy\u{1f}ontology', \
                 graph: 'https://ex.org/legacy', role: 'ontology', ontologyIri: '', \
                 version: '', sha256: '', active: true, loadedAt: '', \
                 appliesTo: '[]', imports: '[]'})",
            )
            .unwrap();
        let conn = store.connection().unwrap();
        store.ensure_table_on(&conn).unwrap();
        let rows = store.load_entries_with_metadata().unwrap();
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].0.graph.to_string(), "<https://ex.org/legacy>");
        assert_eq!(rows[0].1, SchemaEntryMetadata::default());
    }

    #[test]
    fn blank_node_ids_round_trip_graph_qualified_without_collision() {
        let store = LadybugSchemaStore::open_in_memory().unwrap();
        let scope = NamespaceProjectionScope::new("demo");
        let conn = store.connection().unwrap();
        store.ensure_managed_namespace_table_on(&conn).unwrap();
        let b = oxrdf::BlankNode::new("b1").unwrap();
        let mk = |g: &str| {
            (
                g.to_owned(),
                oxrdf::Triple {
                    subject: b.clone().into(),
                    predicate: oxrdf::NamedNode::new("http://ex.org/p").unwrap(),
                    object: oxrdf::Literal::new_simple_literal("v").into(),
                },
            )
        };
        let g1 = "<urn:g1>".to_owned();
        let g2 = "<urn:g2>".to_owned();
        store
            .ingest_quads_on(&conn, &[mk(&g1), mk(&g2)], &scope)
            .unwrap();
        let ids = store
            .cypher("MATCH (n:RdfNode) WHERE n.kind = 'blank' RETURN n.id ORDER BY n.id")
            .unwrap();
        assert_eq!(ids.len(), 2, "distinct blank-node ids: {ids:?}");
        assert_ne!(ids[0][0], ids[1][0]);
        assert!(ids[0][0].ends_with("_:b1"));
        assert!(ids[1][0].ends_with("_:b1"));

        let rows1 = store.read_triples_on(&conn, &g1, &scope).unwrap();
        let rows2 = store.read_triples_on(&conn, &g2, &scope).unwrap();
        assert_eq!(rows1.len(), 1);
        assert_eq!(rows2.len(), 1);
        assert_eq!(rows1[0].subject, "_:b1");
        assert_eq!(rows2[0].subject, "_:b1");
    }

    #[test]
    fn resolve_node_does_not_fall_back_outside_projection_scope() {
        let store = LadybugSchemaStore::open_in_memory().unwrap();
        let scope_a = NamespaceProjectionScope::new("ns-a");
        let scope_b = NamespaceProjectionScope::new("ns-b");
        let conn = store.connection().unwrap();
        store.ensure_managed_namespace_table_on(&conn).unwrap();
        let g = GraphName::NamedNode(NamedNode::new("urn:ga").unwrap());
        let glabel = graph_label(&g);
        store
            .project_ontology_on(
                &conn,
                &g,
                &[oxrdf::Triple {
                    subject: oxrdf::NamedNode::new("http://ex.org/C").unwrap().into(),
                    predicate: oxrdf::NamedNode::new(RDF_TYPE).unwrap(),
                    object: oxrdf::NamedNode::new(OWL_CLASS).unwrap().into(),
                }],
                &scope_a,
            )
            .unwrap();
        let iri = "http://ex.org/C";
        let in_a = store
            .existing_ids_scoped_on(&conn, "OntologyClass", &scope_a)
            .unwrap();
        let in_b = store
            .existing_ids_scoped_on(&conn, "OntologyClass", &scope_b)
            .unwrap();
        let resolved_a = resolve_node_scoped(&in_a, &scope_a, &glabel, iri);
        let resolved_b = resolve_node_scoped(&in_b, &scope_b, &glabel, iri);
        assert!(resolved_a.is_some(), "in-scope resolve should find node");
        assert!(
            resolved_b.is_none(),
            "out-of-scope resolve must not fall back"
        );
    }

    #[test]
    fn delete_graph_triples_keeps_rdfnode_referenced_by_other_in_scope_graph() {
        let store = LadybugSchemaStore::open_in_memory().unwrap();
        let scope = NamespaceProjectionScope::new("demo");
        let conn = store.connection().unwrap();
        store.ensure_managed_namespace_table_on(&conn).unwrap();
        let g1 = "<urn:g1>".to_owned();
        let g2 = "<urn:g2>".to_owned();
        let s = oxrdf::NamedNode::new("http://ex.org/s").unwrap();
        let p = oxrdf::NamedNode::new("http://ex.org/p").unwrap();
        let o = oxrdf::NamedNode::new("http://ex.org/o").unwrap();
        let t = |g: &str| {
            (
                g.to_owned(),
                oxrdf::Triple {
                    subject: s.clone().into(),
                    predicate: p.clone(),
                    object: o.clone().into(),
                },
            )
        };
        store
            .ingest_quads_on(&conn, &[t(&g1), t(&g2)], &scope)
            .unwrap();
        store.delete_graph_triples_on(&conn, &g1, &scope).unwrap();
        let rows2 = store.read_triples_on(&conn, &g2, &scope).unwrap();
        assert_eq!(rows2.len(), 1);
        assert_eq!(rows2[0].subject, "<http://ex.org/s>");
        assert_eq!(rows2[0].object, "<http://ex.org/o>");
        let rows1 = store.read_triples_on(&conn, &g1, &scope).unwrap();
        assert!(rows1.is_empty());
    }

    #[test]
    fn managed_namespace_rows_are_scoped_not_global() {
        let store = LadybugSchemaStore::open_in_memory().unwrap();
        let scope_a = NamespaceProjectionScope::new("ns-a");
        let scope_b = NamespaceProjectionScope::new("ns-b");
        let conn = store.connection().unwrap();
        store.ensure_managed_namespace_table_on(&conn).unwrap();
        store
            .upsert_managed_namespace_on(
                &conn,
                &scope_a,
                &NamespaceInfo {
                    iri: "http://ex.org/".to_owned(),
                    prefix: "ex".to_owned(),
                    graphs: vec!["<urn:ga>".to_owned()],
                    terms: 1,
                    triples: 2,
                },
            )
            .unwrap();
        store
            .upsert_managed_namespace_on(
                &conn,
                &scope_b,
                &NamespaceInfo {
                    iri: "http://ex.org/".to_owned(),
                    prefix: "exb".to_owned(),
                    graphs: vec!["<urn:gb>".to_owned()],
                    terms: 3,
                    triples: 4,
                },
            )
            .unwrap();
        let rows = store.list_managed_namespaces_on(&conn, &scope_a).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].iri, "http://ex.org/");
        assert_eq!(rows[0].prefix, "ex");
        assert_eq!(rows[0].terms, 1);
        let rows_b = store.list_managed_namespaces_on(&conn, &scope_b).unwrap();
        assert_eq!(rows_b.len(), 1);
        assert_eq!(rows_b[0].prefix, "exb");
        assert_eq!(rows_b[0].terms, 3);
    }

    #[test]
    fn cross_namespace_stub_creation_is_not_suppressed_by_other_scope() {
        let store = LadybugSchemaStore::open_in_memory().unwrap();
        let scope_a = NamespaceProjectionScope::new("ns-a");
        let scope_b = NamespaceProjectionScope::new("ns-b");
        let conn = store.connection().unwrap();
        store.ensure_managed_namespace_table_on(&conn).unwrap();
        let ga = GraphName::NamedNode(NamedNode::new("urn:ga").unwrap());
        let gb = GraphName::NamedNode(NamedNode::new("urn:gb").unwrap());
        store
            .project_ontology_on(
                &conn,
                &ga,
                &[oxrdf::Triple {
                    subject: oxrdf::NamedNode::new("http://ex.org/C").unwrap().into(),
                    predicate: oxrdf::NamedNode::new(RDF_TYPE).unwrap(),
                    object: oxrdf::NamedNode::new(OWL_CLASS).unwrap().into(),
                }],
                &scope_a,
            )
            .unwrap();
        store
            .project_ontology_on(
                &conn,
                &gb,
                &[
                    oxrdf::Triple {
                        subject: oxrdf::NamedNode::new("http://ex.org/p").unwrap().into(),
                        predicate: oxrdf::NamedNode::new(RDF_TYPE).unwrap(),
                        object: oxrdf::NamedNode::new(OWL_OBJECT_PROPERTY).unwrap().into(),
                    },
                    oxrdf::Triple {
                        subject: oxrdf::NamedNode::new("http://ex.org/p").unwrap().into(),
                        predicate: oxrdf::NamedNode::new(RDFS_DOMAIN).unwrap(),
                        object: oxrdf::NamedNode::new("http://ex.org/C").unwrap().into(),
                    },
                ],
                &scope_b,
            )
            .unwrap();
        let class_ids_b = store
            .existing_ids_scoped_on(&conn, "OntologyClass", &scope_b)
            .unwrap();
        let has_c_in_b = class_ids_b
            .iter()
            .any(|id| id.ends_with("\x1fhttp://ex.org/C"));
        assert!(
            has_c_in_b,
            "scope B must create its own stub for C: {class_ids_b:?}"
        );
        let domains = store
            .cypher_params(
                "MATCH (p:OntologyProperty)-[:DOMAIN]->(c:OntologyClass) WHERE p.graph = $g RETURN p.id, c.id",
                vec![("g", Value::String(graph_label(&gb)))],
            )
            .unwrap();
        assert_eq!(domains.len(), 1, "domain edge expected: {domains:?}");
        let prop_id = &domains[0][0];
        let class_id = &domains[0][1];
        let b_scope = &scope_b.namespace_key;
        assert!(
            prop_id.starts_with(&format!("{b_scope}\x1f")),
            "prop in B scope: {prop_id}"
        );
        assert!(
            class_id.starts_with(&format!("{b_scope}\x1f")),
            "domain class in B scope: {class_id}"
        );
    }

    #[test]
    fn namespace_prefixes_do_not_leak_between_scopes() {
        let store = LadybugSchemaStore::open_in_memory().unwrap();
        let scope_a = NamespaceProjectionScope::new("ns-a");
        let scope_b = NamespaceProjectionScope::new("ns-b");
        let conn = store.connection().unwrap();
        store.ensure_managed_namespace_table_on(&conn).unwrap();
        store
            .upsert_managed_namespace_on(
                &conn,
                &scope_a,
                &NamespaceInfo {
                    iri: "http://ex.org/".to_owned(),
                    prefix: "exa".to_owned(),
                    graphs: vec!["<urn:ga>".to_owned()],
                    terms: 1,
                    triples: 0,
                },
            )
            .unwrap();
        store
            .upsert_managed_namespace_on(
                &conn,
                &scope_b,
                &NamespaceInfo {
                    iri: "http://ex.org/".to_owned(),
                    prefix: "exb".to_owned(),
                    graphs: vec!["<urn:gb>".to_owned()],
                    terms: 1,
                    triples: 0,
                },
            )
            .unwrap();
        let a = store.list_managed_namespaces_on(&conn, &scope_a).unwrap();
        assert_eq!(a.len(), 1);
        assert_eq!(a[0].prefix, "exa", "A prefix must remain unchanged");
    }

    #[test]
    fn equal_content_iris_have_distinct_managed_ids_across_namespaces() {
        let store = LadybugSchemaStore::open_in_memory().unwrap();
        let scope_a = NamespaceProjectionScope::new("ns-a");
        let scope_b = NamespaceProjectionScope::new("ns-b");
        let conn = store.connection().unwrap();
        store.ensure_managed_namespace_table_on(&conn).unwrap();
        let ga = GraphName::NamedNode(NamedNode::new("urn:ga").unwrap());
        let gb = GraphName::NamedNode(NamedNode::new("urn:gb").unwrap());
        let triple = oxrdf::Triple {
            subject: oxrdf::NamedNode::new("http://ex.org/C").unwrap().into(),
            predicate: oxrdf::NamedNode::new(RDF_TYPE).unwrap(),
            object: oxrdf::NamedNode::new(OWL_CLASS).unwrap().into(),
        };
        store
            .project_ontology_on(&conn, &ga, std::slice::from_ref(&triple), &scope_a)
            .unwrap();
        store
            .project_ontology_on(&conn, &gb, std::slice::from_ref(&triple), &scope_b)
            .unwrap();
        let ids_a = store
            .existing_ids_scoped_on(&conn, "OntologyClass", &scope_a)
            .unwrap();
        let ids_b = store
            .existing_ids_scoped_on(&conn, "OntologyClass", &scope_b)
            .unwrap();
        let a: Vec<_> = ids_a
            .iter()
            .filter(|id| id.ends_with("\x1fhttp://ex.org/C"))
            .collect();
        let b: Vec<_> = ids_b
            .iter()
            .filter(|id| id.ends_with("\x1fhttp://ex.org/C"))
            .collect();
        assert_eq!(a.len(), 1);
        assert_eq!(b.len(), 1);
        assert_ne!(a[0], b[0], "managed ids must be distinct across namespaces");
        let rows = store
            .cypher("MATCH (c:OntologyClass) RETURN c.id, c.iri ORDER BY c.id")
            .unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0][1], "http://ex.org/C");
        assert_eq!(rows[1][1], "http://ex.org/C");
        assert!(
            rows[0][0].contains(&scope_a.namespace_key)
                || rows[0][0].contains(&scope_b.namespace_key)
        );
        assert!(
            rows[1][0].contains(&scope_a.namespace_key)
                || rows[1][0].contains(&scope_b.namespace_key)
        );
    }

    #[test]
    fn managed_namespace_migration_preserves_legacy_global_namespace_rows() {
        let store = LadybugSchemaStore::open_in_memory().unwrap();
        let conn = store.connection().unwrap();
        conn.query(
            "CREATE (:Namespace {iri: 'http://legacy.org/', prefix: 'leg', sourceGraphs: '[\"<urn:old>\"]', termCount: 7, triples: 9})",
        )
        .unwrap();
        let before = store
            .cypher(
                "MATCH (n:Namespace) RETURN n.iri, n.prefix, n.sourceGraphs, n.termCount, n.triples ORDER BY n.iri",
            )
            .unwrap();
        store.ensure_managed_namespace_table_on(&conn).unwrap();
        let scope = NamespaceProjectionScope::new("demo");
        store
            .upsert_managed_namespace_on(
                &conn,
                &scope,
                &NamespaceInfo {
                    iri: "http://ex.org/".to_owned(),
                    prefix: "ex".to_owned(),
                    graphs: vec!["<urn:g>".to_owned()],
                    terms: 1,
                    triples: 2,
                },
            )
            .unwrap();
        let after = store
            .cypher(
                "MATCH (n:Namespace) RETURN n.iri, n.prefix, n.sourceGraphs, n.termCount, n.triples ORDER BY n.iri",
            )
            .unwrap();
        assert_eq!(
            before, after,
            "legacy Namespace rows must remain byte-identical"
        );
        let managed = store.list_managed_namespaces_on(&conn, &scope).unwrap();
        assert_eq!(managed.len(), 1);
        assert_eq!(managed[0].iri, "http://ex.org/");
    }
    #[test]
    fn ingest_quads_on_uses_connection_and_rolls_back_with_caller_tx() {
        let store = LadybugSchemaStore::open_in_memory().unwrap();
        let scope = NamespaceProjectionScope::new("demo");
        let conn = store.connection().unwrap();
        store.ensure_table_on(&conn).unwrap();
        store.ensure_managed_namespace_table_on(&conn).unwrap();
        conn.query("BEGIN TRANSACTION").unwrap();
        let g = "<urn:g>".to_owned();
        let t = (
            g.clone(),
            oxrdf::Triple {
                subject: oxrdf::NamedNode::new("http://ex.org/s").unwrap().into(),
                predicate: oxrdf::NamedNode::new("http://ex.org/p").unwrap(),
                object: oxrdf::Literal::new_simple_literal("v").into(),
            },
        );
        store.ingest_quads_on(&conn, &[t], &scope).unwrap();
        conn.query("ROLLBACK").unwrap();
        let rows = store.read_triples_on(&conn, &g, &scope).unwrap();
        assert!(
            rows.is_empty(),
            "rollback should hide rows on supplied conn: {rows:?}"
        );
        let conn2 = store.connection().unwrap();
        let rows2 = store.read_triples_on(&conn2, &g, &scope).unwrap();
        assert!(
            rows2.is_empty(),
            "rollback must not leak to fresh conn: {rows2:?}"
        );
    }

    #[test]
    fn add_on_project_graph_content_on_and_verify_on_use_supplied_connection() {
        let catalog = crate::Catalog::new().unwrap();
        let scope = NamespaceProjectionScope::new("demo");
        let conn = catalog.connect().unwrap();
        catalog.ensure_table_on(&conn).unwrap();
        let graph = oxrdf::GraphNameRef::NamedNode(
            oxrdf::NamedNodeRef::new("urn:neurostrata:ontology:demo:g").unwrap(),
        );
        let doc = b"@prefix ex: <http://ex.org/> .\n@prefix owl: <http://www.w3.org/2002/07/owl#> .\nex:C a owl:Class .\n";
        conn.query("BEGIN TRANSACTION").unwrap();
        let _entry = catalog
            .add_on(
                &conn,
                crate::AddOnRequest {
                    role: crate::registry::SchemaRole::Ontology,
                    graph,
                    document: doc,
                    format: oxrdfio::RdfFormat::Turtle,
                    options: &crate::AddOptions::default(),
                    scope: &scope,
                },
            )
            .unwrap();
        let projected = catalog
            .project_graph_content_on(&conn, graph, &scope)
            .unwrap();
        assert!(projected.classes >= 1, "projected: {projected:?}");
        let drift = catalog.verify_on(&conn, graph, doc).unwrap();
        assert!(matches!(drift, crate::Drift::Same));
        conn.query("ROLLBACK").unwrap();
        let conn2 = catalog.connect().unwrap();
        let rows = catalog
            .read_triples_on(&conn2, &graph_token(graph), &scope)
            .unwrap();
        assert!(
            rows.is_empty(),
            "rolled back tx must leave no rows: {rows:?}"
        );
    }

    #[test]
    fn schemas_for_on_resolves_transitive_imports_within_scope_only() {
        let catalog = crate::Catalog::new().unwrap();
        let scope = NamespaceProjectionScope::new("demo");
        let other = NamespaceProjectionScope::new("other");
        let conn = catalog.connect().unwrap();
        catalog.ensure_table_on(&conn).unwrap();
        let base = oxrdf::GraphNameRef::NamedNode(
            oxrdf::NamedNodeRef::new("urn:neurostrata:ontology:demo:base").unwrap(),
        );
        let base_doc = b"@prefix ex: <http://ex.org/> .\n@prefix owl: <http://www.w3.org/2002/07/owl#> .\n<urn:neurostrata:ontology:demo:base> a owl:Ontology .\nex:Base a owl:Class .\n";
        catalog
            .add_on(
                &conn,
                crate::AddOnRequest {
                    role: crate::registry::SchemaRole::Ontology,
                    graph: base,
                    document: base_doc,
                    format: oxrdfio::RdfFormat::Turtle,
                    options: &crate::AddOptions::default(),
                    scope: &scope,
                },
            )
            .unwrap();
        let child = oxrdf::GraphNameRef::NamedNode(
            oxrdf::NamedNodeRef::new("urn:neurostrata:ontology:demo:child").unwrap(),
        );
        let child_doc = b"@prefix ex: <http://ex.org/> .\n@prefix owl: <http://www.w3.org/2002/07/owl#> .\n<urn:neurostrata:ontology:demo:child> a owl:Ontology ; owl:imports <urn:neurostrata:ontology:demo:base> .\nex:Child a owl:Class .\n";
        let opts = crate::AddOptions {
            applies_to: vec![oxrdf::GraphName::NamedNode(
                oxrdf::NamedNode::new_unchecked("urn:neurostrata:ontology:demo:data"),
            )],
            ..crate::AddOptions::default()
        };
        catalog
            .add_on(
                &conn,
                crate::AddOnRequest {
                    role: crate::registry::SchemaRole::Ontology,
                    graph: child,
                    document: child_doc,
                    format: oxrdfio::RdfFormat::Turtle,
                    options: &opts,
                    scope: &scope,
                },
            )
            .unwrap();
        let target = oxrdf::GraphNameRef::NamedNode(
            oxrdf::NamedNodeRef::new("urn:neurostrata:ontology:demo:data").unwrap(),
        );
        let got = catalog
            .schemas_for_on(&conn, target, crate::registry::SchemaRole::Ontology, &scope)
            .unwrap();
        let names: Vec<String> = got.iter().map(|e| e.graph.to_string()).collect();
        assert!(
            names.iter().any(|n| n.contains("child")),
            "child missing: {names:?}"
        );
        assert!(
            names.iter().any(|n| n.contains("base")),
            "base missing (transitive): {names:?}"
        );
        let got_other = catalog
            .schemas_for_on(&conn, target, crate::registry::SchemaRole::Ontology, &other)
            .unwrap();
        assert!(
            got_other.is_empty(),
            "out-of-scope should not resolve: {got_other:?}"
        );
    }

    #[test]
    fn drop_graph_on_unregister_on_are_scope_safe() {
        let catalog = crate::Catalog::new().unwrap();
        let scope_a = NamespaceProjectionScope::new("ns-a");
        let scope_b = NamespaceProjectionScope::new("ns-b");
        let conn = catalog.connect().unwrap();
        catalog.ensure_table_on(&conn).unwrap();
        let ga = oxrdf::GraphNameRef::NamedNode(
            oxrdf::NamedNodeRef::new("urn:neurostrata:ontology:ns-a:a").unwrap(),
        );
        let gb = oxrdf::GraphNameRef::NamedNode(
            oxrdf::NamedNodeRef::new("urn:neurostrata:ontology:ns-b:b").unwrap(),
        );
        let doc = b"@prefix ex: <http://ex.org/> .\n@prefix owl: <http://www.w3.org/2002/07/owl#> .\nex:C a owl:Class .\n";
        catalog
            .add_on(
                &conn,
                crate::AddOnRequest {
                    role: crate::registry::SchemaRole::Ontology,
                    graph: ga,
                    document: doc,
                    format: oxrdfio::RdfFormat::Turtle,
                    options: &crate::AddOptions::default(),
                    scope: &scope_a,
                },
            )
            .unwrap();
        catalog
            .add_on(
                &conn,
                crate::AddOnRequest {
                    role: crate::registry::SchemaRole::Ontology,
                    graph: gb,
                    document: doc,
                    format: oxrdfio::RdfFormat::Turtle,
                    options: &crate::AddOptions::default(),
                    scope: &scope_b,
                },
            )
            .unwrap();
        catalog.drop_graph_on(&conn, ga, &scope_a).unwrap();
        let a_rows = catalog
            .read_triples_on(&conn, &graph_token(ga), &scope_a)
            .unwrap();
        assert!(a_rows.is_empty(), "A should be dropped");
        let b_rows = catalog
            .read_triples_on(&conn, &graph_token(gb), &scope_b)
            .unwrap();
        assert!(!b_rows.is_empty(), "B must remain after dropping A");
        catalog.unregister_on(&conn, gb).unwrap();
        let listed = catalog.list_on(&conn).unwrap();
        assert!(
            !listed.iter().any(|e| e.graph.as_ref() == gb),
            "B should be unregistered"
        );
    }

    #[test]
    fn upsert_on_and_remove_graph_on_reject_out_of_scope_graph() {
        let store = LadybugSchemaStore::open_in_memory().unwrap();
        let conn = store.connection().unwrap();
        store.ensure_table_on(&conn).unwrap();
        let scope_a = NamespaceProjectionScope::new("ns-a");
        let scope_b = NamespaceProjectionScope::new("ns-b");
        let graph = oxrdf::GraphName::NamedNode(oxrdf::NamedNode::new_unchecked(
            "urn:neurostrata:ontology:ns-a:g",
        ));
        let entry =
            crate::registry::SchemaGraph::new(graph.clone(), crate::registry::SchemaRole::Ontology);
        store.upsert_on(&conn, &entry, &scope_a).unwrap();
        let err = store.upsert_on(&conn, &entry, &scope_b).unwrap_err();
        assert!(
            format!("{err}").contains("outside namespace scope"),
            "err: {err}"
        );
        let err = store.remove_graph_on(&conn, &graph, &scope_b).unwrap_err();
        assert!(
            format!("{err}").contains("outside namespace scope"),
            "err: {err}"
        );
        // in-scope remove works
        store.remove_graph_on(&conn, &graph, &scope_a).unwrap();
    }

    #[test]
    fn add_on_shacl_projects_shapes_constraints_scoped() {
        let catalog = crate::Catalog::new().unwrap();
        let scope_a = NamespaceProjectionScope::new("ns-a");
        let conn = catalog.connect().unwrap();
        catalog.ensure_table_on(&conn).unwrap();
        let graph = oxrdf::GraphNameRef::NamedNode(
            oxrdf::NamedNodeRef::new("urn:neurostrata:ontology:ns-a:shape").unwrap(),
        );
        let doc = br#"
@prefix sh: <http://www.w3.org/ns/shacl#> .
@prefix ex: <http://ex.org/> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
ex:PersonShape a sh:NodeShape ;
  sh:targetClass ex:Person ;
  sh:property [
    sh:path ex:name ;
    sh:datatype xsd:string ;
    sh:minCount 1 ;
  ] .
"#;
        let entry = catalog
            .add_on(
                &conn,
                crate::AddOnRequest {
                    role: crate::registry::SchemaRole::Shacl,
                    graph,
                    document: doc,
                    format: oxrdfio::RdfFormat::Turtle,
                    options: &crate::AddOptions::default(),
                    scope: &scope_a,
                },
            )
            .unwrap();
        assert_eq!(entry.role, crate::registry::SchemaRole::Shacl);
        let shapes: Vec<Vec<String>> = catalog
            .cypher("MATCH (s:ShaclShape) RETURN s.id, s.graph")
            .unwrap();
        assert!(
            shapes.iter().any(
                |r| r.get(1).map(|g| g.as_str()) == Some("urn:neurostrata:ontology:ns-a:shape")
            ),
            "shapes: {shapes:?}"
        );
        let constraints: Vec<Vec<String>> = catalog
            .cypher("MATCH (p:ShaclProperty) RETURN p.id, p.path, p.graph")
            .unwrap();
        assert!(
            constraints
                .iter()
                .any(|r| r.get(1).map(|p| p.as_str()) == Some("http://ex.org/name")),
            "constraints: {constraints:?}"
        );
        // scope isolation: ids should be scoped to ns-a
        assert!(
            shapes.iter().all(|r| r[0].starts_with("ns-a\x1f")),
            "shape ids not scoped: {shapes:?}"
        );
        // other scope sees no projected shapes for this graph
        let b_shapes = catalog
            .cypher("MATCH (s:ShaclShape) WHERE s.id STARTS WITH 'ns-b\x1f' RETURN s.id")
            .unwrap();
        assert!(b_shapes.is_empty(), "scope b leaked: {b_shapes:?}");
    }

    #[test]
    fn committed_projection_survives_checkpoint_latch_reopen() {
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("t.lbdb");
        let scope = NamespaceProjectionScope::new("demo");
        {
            let db = std::sync::Arc::new(
                lbug::Database::new(&db_path, lbug::SystemConfig::default()).unwrap(),
            );
            let catalog = crate::Catalog::from_database_uninitialized(db, &db_path);
            let conn = catalog.connect().unwrap();
            catalog.ensure_table_on(&conn).unwrap();
            let graph = oxrdf::GraphNameRef::NamedNode(
                oxrdf::NamedNodeRef::new("urn:neurostrata:ontology:demo:g").unwrap(),
            );
            let doc = b"@prefix ex: <http://ex.org/> .\n@prefix owl: <http://www.w3.org/2002/07/owl#> .\nex:C a owl:Class .\n";
            catalog
                .add_on(
                    &conn,
                    crate::AddOnRequest {
                        role: crate::registry::SchemaRole::Ontology,
                        graph,
                        document: doc,
                        format: oxrdfio::RdfFormat::Turtle,
                        options: &crate::AddOptions::default(),
                        scope: &scope,
                    },
                )
                .unwrap();
            let rows = catalog
                .read_triples_on(&conn, &graph_token(graph), &scope)
                .unwrap();
            assert!(
                !rows.is_empty(),
                "projection should be present before reopen"
            );
        }
        {
            let db = std::sync::Arc::new(
                lbug::Database::new(&db_path, lbug::SystemConfig::default()).unwrap(),
            );
            let catalog = crate::Catalog::from_database_uninitialized(db, &db_path);
            let conn = catalog.connect().unwrap();
            let graph = oxrdf::GraphNameRef::NamedNode(
                oxrdf::NamedNodeRef::new("urn:neurostrata:ontology:demo:g").unwrap(),
            );
            let rows = catalog
                .read_triples_on(&conn, &graph_token(graph), &scope)
                .unwrap();
            assert!(!rows.is_empty(), "projection should survive reopen");
        }
    }

    /// A punned IRI — declared both `owl:Class` and `owl:ObjectProperty` — with
    /// two `rdfs:comment` values. The class keeps the first comment and the
    /// property's comment stays empty, because the class arm owns the comment
    /// slot even when it is already filled and must never fall through to the
    /// property arm. Both projections must agree.
    #[test]
    fn second_comment_on_a_punned_iri_does_not_fall_through_to_the_property() {
        const IRI: &str = "http://ex.org/punned";
        let triple = |predicate: &str, object: oxrdf::Term| oxrdf::Triple {
            subject: oxrdf::NamedNode::new(IRI).unwrap().into(),
            predicate: oxrdf::NamedNode::new(predicate).unwrap(),
            object,
        };
        let triples = [
            triple(RDF_TYPE, oxrdf::NamedNode::new(OWL_CLASS).unwrap().into()),
            triple(
                RDF_TYPE,
                oxrdf::NamedNode::new(OWL_OBJECT_PROPERTY).unwrap().into(),
            ),
            // Declaration order decides which comment is "first".
            triple(
                RDFS_COMMENT,
                oxrdf::Literal::new_simple_literal("first").into(),
            ),
            triple(
                RDFS_COMMENT,
                oxrdf::Literal::new_simple_literal("second").into(),
            ),
        ];

        // Whole-registry projection, on the store's own connection.
        let store = LadybugSchemaStore::open_in_memory().unwrap();
        let graph = GraphName::NamedNode(NamedNode::new("urn:punned:whole").unwrap());
        store.project_ontology(&graph, &triples).unwrap();
        let rows = store
            .cypher("MATCH (c:OntologyClass) RETURN c.comment")
            .unwrap();
        assert_eq!(rows.len(), 1, "one projected class: {rows:?}");
        assert_eq!(rows[0][0], "first");
        let rows = store
            .cypher("MATCH (p:OntologyProperty) RETURN p.comment")
            .unwrap();
        assert_eq!(rows.len(), 1, "one projected property: {rows:?}");
        assert_eq!(
            rows[0][0], "",
            "the class's second comment must be dropped, not handed to the property"
        );

        // Scoped projection, on a caller-held connection.
        let store = LadybugSchemaStore::open_in_memory().unwrap();
        let scope = NamespaceProjectionScope::new("punned");
        let conn = store.connection().unwrap();
        store.ensure_managed_namespace_table_on(&conn).unwrap();
        let graph = GraphName::NamedNode(NamedNode::new("urn:punned:on").unwrap());
        store
            .project_ontology_on(&conn, &graph, &triples, &scope)
            .unwrap();
        let rows = store
            .cypher("MATCH (c:OntologyClass) RETURN c.comment")
            .unwrap();
        assert_eq!(rows.len(), 1, "one projected class: {rows:?}");
        assert_eq!(rows[0][0], "first");
        let rows = store
            .cypher("MATCH (p:OntologyProperty) RETURN p.comment")
            .unwrap();
        assert_eq!(rows.len(), 1, "one projected property: {rows:?}");
        assert_eq!(
            rows[0][0], "",
            "the class's second comment must be dropped, not handed to the property"
        );
    }
}
