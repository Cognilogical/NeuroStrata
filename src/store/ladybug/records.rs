use super::LadybugStore;
use super::MemoryPayload;
use super::ONTOLOGY_MEMORY_TYPE;
use super::QUARANTINE_NAMESPACE;
use super::Result;
use super::RowResult;
use super::TRUSTED_VAULT_IMPORT_MARKER;
use super::Value;
use super::cypher_float_array;
use super::escape_ladybug_string;
use super::estimate_memory_write_bytes;
use super::is_trusted_vault_import;
use super::metadata_claims_vault_provenance;
use super::parse_metadata_or_warn;
use super::reject_embedded_namespace;
use super::strip_vault_provenance;
use lbug::Connection;

impl LadybugStore {
    /// The write behind `append_record` and `put_record`: one write turn,
    /// no store reads before it.
    ///
    /// `upsert` reads the store before it writes: a legacy-alias lookup, an
    /// ontology refresh (a typed scan of the namespace) and the symbol list
    /// for mention detection. A machine-made record with no edges, topology or
    /// domain has nothing for the first two to resolve, and on a large store
    /// the ontology read alone took 114-127 ms of a 170-373 ms audit write
    /// (median of 9). The bus that writes these records drops a subscriber at
    /// 250 ms. Mention detection is skipped on purpose: a machine-made
    /// record's text is not about the code its words happen to match, so it
    /// gets no `mentions` and no mention-detector edges, and an update in
    /// place removes any it carried. Metadata `upsert` would resolve first is
    /// refused rather than stored unresolved.
    pub(super) async fn write_machine_record(
        &self,
        namespace: &str,
        id: &str,
        vector: Vec<f32>,
        mut payload: MemoryPayload,
        replace: bool,
    ) -> Result<()> {
        crate::domain::validate_id_for_namespace(id, namespace)?;
        let id = crate::domain::canonicalize_id_for_namespace(id, namespace)?;
        crate::domain::validate_namespace(namespace)?;
        crate::domain::validate_id(&id)?;
        if namespace == QUARANTINE_NAMESPACE {
            anyhow::bail!("namespace '_quarantine' is reserved for store migration");
        }
        reject_embedded_namespace(namespace, "an ingested record")?;
        // An ontology row owns a managed projection that only the upsert path
        // validates and synchronizes; a machine record would desynchronize it.
        if payload.memory_type == ONTOLOGY_MEMORY_TYPE {
            anyhow::bail!("an ontology row owns a managed projection; use upsert");
        }
        if crate::registry::is_registry_row(&payload.metadata) {
            anyhow::bail!("a registry row owns a managed projection; use upsert");
        }
        if let Some(key) = [
            "related_to",
            "contained_by",
            "governs",
            "extracted_from",
            "depends_on",
            "topology",
            "domain",
            "mentions",
        ]
        .iter()
        .find(|key| payload.metadata.get(**key).is_some())
        {
            anyhow::bail!("a machine-made record does not resolve metadata.{key}; use upsert");
        }
        // `upsert` refreshes the namespace's ontology after writing these two.
        if payload.memory_type == "action_type"
            || crate::registry::is_registry_row(&payload.metadata)
            || id == crate::registry::registry_row_id(namespace)
        {
            anyhow::bail!("an action type or registry row refreshes the ontology; use upsert");
        }
        self.guard_first_write()?;
        self.check_data_bearing_identity()?;

        // F0547/F0548/F0555: strip spoofed vault provenance/capability markers.
        // Trust only the internal vault import marker (not spoofable agent_name,
        // not mutable existing-row vault_source metadata).
        if is_trusted_vault_import(&payload.metadata) {
            if let Some(obj) = payload.metadata.as_object_mut() {
                obj.remove(TRUSTED_VAULT_IMPORT_MARKER);
            }
        } else if metadata_claims_vault_provenance(&payload.metadata) {
            strip_vault_provenance(&mut payload.metadata);
        } else if let Some(obj) = payload.metadata.as_object_mut() {
            obj.remove(TRUSTED_VAULT_IMPORT_MARKER);
        }

        // An empty vector means what an all-zero one means: no embedder
        // produced it, so the record carries metadata only. Normalizing it to
        // the store's zero vector keeps this write path in agreement with
        // `upsert`, which treats `vec![]` the same way (#632).
        let vector = if vector.is_empty() {
            vec![0.0; self.dimensions]
        } else {
            vector
        };
        // A metadata-only record is not embedder output: it must not flip the
        // sidecar to data-bearing before a real vector lands (#587).
        let incoming_real = vector.iter().any(|component| *component != 0.0);
        let first_write_flip = self.first_write_flip(!incoming_real);

        let mut payload = payload;
        if payload.metadata.is_object() {
            crate::domain::materialize_facets_bitemporal(
                &payload.memory_type,
                &mut payload.metadata,
                chrono::Utc::now().timestamp(),
            );
        }
        let safe_id = escape_ladybug_string(&id);
        let safe_ns = escape_ladybug_string(namespace);
        let fields = [
            ("content", escape_ladybug_string(&payload.content)),
            ("user_id", escape_ladybug_string(&payload.user_id)),
            ("memory_type", escape_ladybug_string(&payload.memory_type)),
            (
                "agent_name",
                escape_ladybug_string(payload.agent_name.as_deref().unwrap_or("unknown")),
            ),
            ("location", escape_ladybug_string(&payload.location)),
            (
                "location_lines",
                escape_ladybug_string(&payload.location_lines),
            ),
            (
                "metadata",
                escape_ladybug_string(&serde_json::to_string(&payload.metadata)?),
            ),
        ];
        let vec_str = cypher_float_array(&vector);
        let create = format!(
            "CREATE (m:Memory {{id: '{safe_id}', namespace: '{safe_ns}', {}, embedding: {vec_str}}})",
            fields
                .iter()
                .map(|(k, v)| format!("{k}: '{v}'"))
                .collect::<Vec<_>>()
                .join(", ")
        );
        // An all-zero vector is metadata only: on an update in place it
        // preserves whatever embedding the row already holds instead of
        // erasing a stored real one, the same contract `upsert` keeps (#632).
        let embedding_assignment = if incoming_real {
            format!(", m.embedding = {vec_str}")
        } else {
            String::new()
        };
        let update = format!(
            "MATCH (m:Memory {{id: '{safe_id}', namespace: '{safe_ns}'}}) SET {}{embedding_assignment}",
            fields
                .iter()
                .map(|(k, v)| format!("m.{k} = '{v}'"))
                .collect::<Vec<_>>()
                .join(", ")
        );
        let owner_query =
            format!("MATCH (m:Memory {{id: '{safe_id}'}}) RETURN m.namespace LIMIT 1");
        let drop_mentions = format!(
            "MATCH (a:Memory {{id: '{safe_id}'}})-[r:RELATES_TO]->(b:Memory) WHERE r.extractor = 'mention-detector' DELETE r"
        );
        let namespace_owned = namespace.to_string();
        let id_for_turn = id.clone();
        let what = if replace {
            "writing a record"
        } else {
            "appending a record"
        };
        self.write_with_deadline(what, move |conn| {
            // The target row may already own a managed projection even when
            // this record's own payload is ordinary (a retype-out), and ids are
            // globally unique: probe by id alone so a managed row in ANOTHER
            // namespace gets the same actionable refusal instead of a raw
            // primary-key violation. Ordinary cross-namespace collisions keep
            // their existing handling below.
            let target = conn
                .query(&format!(
                    "MATCH (m:Memory {{id: '{safe_id}'}}) RETURN m.namespace, m.memory_type, m.metadata LIMIT 1"
                ))?
                .next()
                .map(|row| row.row_result())
                .transpose()?;
            if let Some(row) = target {
                let target_namespace = row
                    .first()
                    .map(|value| format!("{value}"))
                    .unwrap_or_default();
                let target_type = row
                    .get(1)
                    .map(|value| format!("{value}"))
                    .unwrap_or_default();
                let target_metadata = row
                    .get(2)
                    .map(|value| format!("{value}"))
                    .unwrap_or_default();
                // Fail closed on unreadable metadata: defaulting it to `{}`
                // would silently bypass the registry-target refusal below.
                // Empty metadata is absence (legacy rows), not malformed JSON.
                let target_metadata: Value = if target_metadata.trim().is_empty() {
                    Value::Null
                } else {
                    serde_json::from_str(&target_metadata).map_err(|error| {
                        anyhow::anyhow!(
                            "memory '{id_for_turn}' has unreadable metadata ({error}); refusing the machine-record write"
                        )
                    })?
                };
                let where_clause = if target_namespace == namespace_owned {
                    String::new()
                } else {
                    format!(" in namespace '{target_namespace}'")
                };
                if target_type == ONTOLOGY_MEMORY_TYPE {
                    anyhow::bail!(
                        "memory '{id_for_turn}' is an ontology row{where_clause}; its managed projection is refreshed only by upsert -- use upsert"
                    );
                }
                if crate::registry::is_registry_row(&target_metadata) {
                    anyhow::bail!(
                        "memory '{id_for_turn}' is a registry row{where_clause}; its managed projection is refreshed only by upsert -- use upsert"
                    );
                }
            }
            if replace {
                let owner = conn
                    .query(&owner_query)?
                    .next()
                    .map(|row| row.row_result())
                    .transpose()?
                    .map(|row| format!("{}", row[0]));
                match owner {
                    Some(owner) if owner != namespace_owned => anyhow::bail!(
                        "cross-namespace id collision: record belongs to namespace '{owner}', cannot write it into '{namespace_owned}'"
                    ),
                    Some(_) => {
                        // Links first: if this fails, the row is unchanged.
                        conn.query(&drop_mentions)?;
                        conn.query(&update)?;
                    }
                    None => {
                        conn.query(&create)?;
                    }
                }
            } else {
                conn.query(&create)?;
            }
            // Only flip the sidecar to data‑bearing for a real vector. An
            // all‑zero vector is metadata‑only, so the store does not
            // prematurely mark itself data‑bearing before a real vector lands
            // (#587).
            if incoming_real {
                first_write_flip.flip_store_state_to_data(false);
            }
            Ok(())
        })
        .await?;
        self.metrics.record(
            namespace,
            crate::telemetry::anomaly::MetricKind::MemoryCount,
            "upsert",
            chrono::Utc::now().timestamp(),
            1.0,
            std::collections::BTreeMap::new(),
        );
        self.lexical_apply_doc(Self::lexical_doc(namespace, &id, &payload));
        Ok(())
    }
}

/// Whether a row came from another instance through the mesh. Such a row is
/// sovereign: no local pass may rewrite it.
pub(crate) fn has_foreign_mesh_origin(metadata: &Value) -> bool {
    metadata
        .get("mesh")
        .and_then(Value::as_object)
        .and_then(|mesh| mesh.get("origin"))
        .and_then(Value::as_str)
        .is_some_and(|origin| {
            origin.eq_ignore_ascii_case("foreign") || origin.eq_ignore_ascii_case("mesh-import")
        })
}

/// A fallible catalog existence probe. Only a genuine "no such table" answer
/// reads as absent; every other catalog/transient error propagates, so callers
/// that must fail closed do.
pub(super) fn table_exists_checked(conn: &Connection, table: &str) -> Result<bool> {
    match conn.query(&format!("CALL table_info('{table}') RETURN *")) {
        Ok(_) => Ok(true),
        Err(error) => {
            let message = error.to_string().to_lowercase();
            if message.contains("does not exist") || message.contains("not found") {
                Ok(false)
            } else {
                Err(error.into())
            }
        }
    }
}

pub(super) fn memory_payload_from_row(row: &[lbug::Value]) -> MemoryPayload {
    let text = |index: usize| {
        row.get(index)
            .map(|value| format!("{value}"))
            .unwrap_or_default()
    };
    let agent_name = text(3);
    MemoryPayload {
        content: text(0),
        user_id: text(1),
        memory_type: text(2),
        agent_name: if agent_name.is_empty() || agent_name == "unknown" {
            None
        } else {
            Some(agent_name)
        },
        location: text(4),
        location_lines: text(5),
        metadata: parse_metadata_or_warn(&text(6), "metadata"),
    }
}

/// Read one memory row's mutable payload inside a caller-owned connection and
/// transaction. `None` means the row is gone.
pub(super) fn memory_payload_in_conn(
    conn: &Connection<'_>,
    namespace: &str,
    id: &str,
) -> Result<Option<MemoryPayload>> {
    let query = format!(
        "MATCH (m:Memory) WHERE m.id = '{}' AND m.namespace = '{}' RETURN m.content, m.user_id, m.memory_type, m.agent_name, m.location, m.location_lines, m.metadata LIMIT 1",
        escape_ladybug_string(id),
        escape_ladybug_string(namespace)
    );
    let Some(row) = conn
        .query(&query)?
        .next()
        .map(|row| row.row_result())
        .transpose()?
    else {
        return Ok(None);
    };
    Ok(Some(memory_payload_from_row(&row)))
}

/// Every registry-row candidate in a namespace: the canonical derived id plus
/// any row whose metadata contains the durable `domain_registry` mark. This is a
/// raw candidate set (no payload-shape or activity prefilter); the shared
/// registry selector decides which row qualifies for active authority vs stored
/// plain read/write use.
pub(super) fn registry_rows_in_conn(
    conn: &Connection<'_>,
    namespace: &str,
) -> Result<Vec<(String, MemoryPayload)>> {
    let canonical_id = crate::registry::registry_row_id(namespace);
    let marker = escape_ladybug_string("\"domain_registry\"");
    let query = format!(
        "MATCH (m:Memory) WHERE m.namespace = '{}' AND (m.metadata CONTAINS '{}' OR m.id = '{}') RETURN m.content, m.user_id, m.memory_type, m.agent_name, m.location, m.location_lines, m.metadata, m.id",
        escape_ladybug_string(namespace),
        marker,
        escape_ladybug_string(&canonical_id)
    );
    let mut rows = Vec::new();
    for row in conn.query(&query)? {
        let row = row.row_result()?;
        let payload = memory_payload_from_row(&row);
        let id = format!("{}", row[7]);
        rows.push((id, payload));
    }
    rows.sort_by(|(a, _), (b, _)| {
        (a != &canonical_id)
            .cmp(&(b != &canonical_id))
            .then_with(|| a.cmp(b))
    });
    Ok(rows)
}

/// The active registry row for catalog and index authority: inactive rows own no
/// managed source, so an archived, retired or mesh-conflicting canonical row
/// does not shadow another active marked row. Ambiguity is refused.
pub(super) fn active_registry_row_in_conn(
    conn: &Connection<'_>,
    namespace: &str,
    now_ts: i64,
) -> Result<Option<(String, MemoryPayload)>> {
    let canonical_id = crate::registry::registry_row_id(namespace);
    let rows = registry_rows_in_conn(conn, namespace)?;
    crate::registry::select_registry_row(
        namespace,
        &canonical_id,
        rows,
        crate::registry::RegistryLookupMode::Active { now_ts },
    )
}

/// The stored registry row for plain readers and in-place writers: the canonical
/// derived id counts regardless of shape/activity, and a single metadata-marked
/// relocated row is found even when inactive. Ambiguity is refused.
pub(super) fn stored_registry_row_in_conn(
    conn: &Connection<'_>,
    namespace: &str,
) -> Result<Option<(String, MemoryPayload)>> {
    let canonical_id = crate::registry::registry_row_id(namespace);
    let rows = registry_rows_in_conn(conn, namespace)?;
    crate::registry::select_registry_row(
        namespace,
        &canonical_id,
        rows,
        crate::registry::RegistryLookupMode::Stored,
    )
}

impl LadybugStore {
    /// Explicit recovery read for rows the store quarantined. Ordinary read
    /// paths must not expose `__neurostrata_migration_quarantine_408_b76e9591`;
    /// an operator-directed repair path can still reach a specific row by id.
    #[cfg(test)]
    pub async fn get_quarantined(&self, id: &str) -> Result<Option<(Vec<f32>, MemoryPayload)>> {
        self.get_row(QUARANTINE_NAMESPACE, id, true).await
    }

    /// Update the non-key columns of a row an earlier release stored under an
    /// id DR-2 now refuses (for example a data-pool registry row whose pool id
    /// carries a slash).
    ///
    /// The strict upsert refuses the address and the engine refuses a `SET` on
    /// a primary key, so the row keeps its legacy identity and is updated in
    /// place. Its embedding slot, edges and lexical identity stay attached;
    /// only the payload columns change. Returns `false` when no such row
    /// exists, so a caller cannot mistake a vanished row for a committed write.
    /// A new row is never minted under an invalid id: the caller writes the
    /// hashed identity instead.
    pub(crate) async fn put_legacy_row_in_place(
        &self,
        namespace: &str,
        id: &str,
        payload: &MemoryPayload,
    ) -> Result<bool> {
        if namespace == QUARANTINE_NAMESPACE {
            anyhow::bail!("namespace '{QUARANTINE_NAMESPACE}' is reserved for store migration");
        }
        reject_embedded_namespace(namespace, "updating a legacy row")?;
        crate::domain::validate_namespace(namespace)?;
        if crate::domain::validate_id(id).is_ok() {
            anyhow::bail!("refusing to bypass DR-2 for the valid id '{id}'");
        }
        // No namespace-prefix ownership check: a legacy composite is not a
        // qualified id, and a pool id may itself contain `::`, which would
        // misread a harmless segment as a foreign owner. The writer turn scopes
        // the update to this exact namespace and id, so it cannot reach another
        // tenant's row.
        let namespace_owned = namespace.to_string();
        let id_owned = id.to_string();
        let content = payload.content.clone();
        let user_id = payload.user_id.clone();
        let memory_type = payload.memory_type.clone();
        let agent_name = payload.agent_name.clone().unwrap_or_default();
        let location = payload.location.clone();
        let location_lines = payload.location_lines.clone();
        let metadata = payload.metadata.to_string();
        // An in-place update rewrites the row's payload fields in full, so
        // it is a growing write for the cap even though it creates no row:
        // admit it with the payload's estimate instead of the unmetered
        // compatibility wrapper.
        let incoming = estimate_memory_write_bytes(0, id, namespace, payload);
        let updated = self
            .write_with_deadline_within_cap("updating a legacy row", Some(incoming), move |conn| {
                let safe_ns = escape_ladybug_string(&namespace_owned);
                let safe_id = escape_ladybug_string(&id_owned);
                let exists = conn
                    .query(&format!(
                        "MATCH (m:Memory) WHERE m.id = '{safe_id}' AND m.namespace = '{safe_ns}' RETURN m.id LIMIT 1"
                    ))?
                    .next()
                    .is_some();
                if !exists {
                    return Ok(false);
                }
                conn.query(&format!(
                    "MATCH (m:Memory) WHERE m.id = '{safe_id}' AND m.namespace = '{safe_ns}' \
                     SET m.content = '{}', m.user_id = '{}', m.memory_type = '{}', \
                     m.agent_name = '{}', m.location = '{}', m.location_lines = '{}', \
                     m.metadata = '{}'",
                    escape_ladybug_string(&content),
                    escape_ladybug_string(&user_id),
                    escape_ladybug_string(&memory_type),
                    escape_ladybug_string(&agent_name),
                    escape_ladybug_string(&location),
                    escape_ladybug_string(&location_lines),
                    escape_ladybug_string(&metadata),
                ))?;
                Ok(true)
            })
            .await?;
        if updated {
            self.lexical_apply_doc(Self::lexical_doc(namespace, id, payload));
        }
        Ok(updated)
    }

    pub(super) async fn get_row(
        &self,
        namespace: &str,
        id: &str,
        include_quarantine: bool,
    ) -> Result<Option<(Vec<f32>, MemoryPayload)>> {
        if namespace == QUARANTINE_NAMESPACE && !include_quarantine {
            return Ok(None);
        }
        let aliased = if include_quarantine {
            Ok(None)
        } else {
            // A qualified read must find the row an older binary wrote bare,
            // through the same alias the write path uses.
            self.resolve_legacy_alias(namespace, id).await
        };
        // The error is kept whole, never flattened to a string: a read that
        // cannot consult the alias table must report the original chain, and a
        // direct hit that answers anyway must say the lookup failed.
        let (aliased, alias_error) = match aliased {
            Ok(aliased) => (aliased, None),
            Err(error) => (None, Some(error)),
        };
        let namespace = namespace.to_string();
        let id = id.to_string();
        let mut candidates = vec![id.clone()];
        if let Some(aliased) = aliased {
            if aliased != id {
                candidates.push(aliased);
            }
        }
        self.with_conn(move |conn| {
            let safe_ns = escape_ladybug_string(&namespace);
            for (index, candidate) in candidates.into_iter().enumerate() {
                let safe_id = escape_ladybug_string(&candidate);
                let query = format!("MATCH (m:Memory) WHERE m.namespace = '{}' AND m.id = '{}' RETURN m.embedding, m.content, m.user_id, m.memory_type, m.agent_name, m.location, m.location_lines, m.metadata", safe_ns, safe_id);
                let mut result = conn.query(&query)?;
                let Some(row) = result.next().map(|r| r.row_result()).transpose()? else { continue };
                if index == 0 {
                    if let Some(error) = &alias_error {
                        tracing::warn!(
                            "legacy alias lookup failed during read; the direct row answered: {error:#}"
                        );
                    }
                }
                let vec = vector_from_value(&row[0])?;
                let content: String = format!("{}", row[1]);
                let uid: String = format!("{}", row[2]);
                let memory_type: String = format!("{}", row[3]);
                let agent_name: String = format!("{}", row[4]);
                let location: String = format!("{}", row[5]);
                let location_lines: String = format!("{}", row[6]);
                let metadata_str: String = format!("{}", row[7]);
                let metadata_val: Value = parse_metadata_or_warn(&metadata_str, "metadata");
                return Ok(Some((
                    vec,
                    MemoryPayload {
                        content,
                        user_id: uid,
                        memory_type,
                        agent_name: Some(agent_name),
                        location,
                        location_lines,
                        metadata: metadata_val,
                    },
                )));
            }
            // A failed alias lookup is only forgiven when the direct row was
            // found above: turning it into a read miss would be silent. The
            // original error (with its source chain) is what the caller gets.
            match alias_error {
                Some(error) => Err(error.context("legacy alias lookup failed during read")),
                None => Ok(None),
            }
        })
        .await
    }
}

/// Read a stored embedding cell into a plain vector. The column is `FLOAT[N]`
/// -- an ARRAY -- but older readers saw a LIST, so both shapes are accepted.
/// A non-numeric cell is corruption, not a shorter vector: it is refused
/// rather than silently dropped.
pub(super) fn vector_from_value(value: &lbug::Value) -> Result<Vec<f32>> {
    let mut vector: Vec<f32> = Vec::new();
    if let lbug::Value::Array(_, values) | lbug::Value::List(_, values) = value {
        for value in values {
            match value {
                lbug::Value::Float(f) => vector.push(*f),
                lbug::Value::Double(d) => vector.push(*d as f32),
                other => anyhow::bail!(
                    "corrupt embedding cell: expected FLOAT or DOUBLE, found {other:?}"
                ),
            }
        }
    }
    Ok(vector)
}

/// The engine's refusal when something else already holds the write
/// transaction. Worth recognising by name: the fix is to wait a moment, not to
/// report a failure, and the in-process lock cannot prevent every case -- the
/// background checkpoint and any other process opening the same database are
/// both outside it.
pub(super) fn is_write_collision(err: &anyhow::Error) -> bool {
    err.to_string()
        .contains("Cannot start a new write transaction")
}

/// Whether a memory has been retired: its `valid_to` has passed, or it names
/// the memory that replaced it (see `is_retired_at`).
///
/// A retired row has to stop surfacing wherever results come from: the vector
/// match, the graph around that match, and the edges relinking replays.
/// Filtering only the first lets the graph hand back what the match left out.
pub(super) fn is_retired(metadata: &Value) -> bool {
    is_retired_at(metadata, chrono::Utc::now().timestamp())
}

/// The retirement check every read surface shares (search, file recall,
/// GraphQL, SPARQL, exports) and the task gate delegates to. Callers that
/// fetch many rows in one pass capture `now` once.
///
/// The time test is `formal_kernel::is_retired_at` on `effective_valid_to`.
/// `archived` is not part of this check, because `include_archived` reads it
/// on its own.
pub(crate) fn is_retired_at(metadata: &Value, now: i64) -> bool {
    crate::formal_kernel::is_retired_at(effective_valid_to(metadata, now), now)
}

/// Explicit retirement markers outside `valid_to`/`superseded_by`: the
/// kernel's `retired` tombstone (bool, or a stringified bool from an import)
/// and a mesh lifecycle state that says the row is no longer active. This is
/// the single reading the store, the task gate, and Lock 2 share, so a
/// marker-only row is retired on every surface, not forgiven on reads.
pub(super) fn explicit_retirement_marker(metadata: &Value) -> bool {
    let retired = match metadata.get("retired") {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => s.eq_ignore_ascii_case("true"),
        _ => false,
    };
    let lifecycle = metadata
        .get("lifecycle_state")
        .and_then(Value::as_str)
        .is_some_and(|s| {
            s.eq_ignore_ascii_case("superseded") || s.eq_ignore_ascii_case("tombstoned")
        });
    retired || lifecycle
}

/// A present `valid_to` value as an epoch second, in whichever shape a writer
/// chose: integer, finite float (truncated), or RFC 3339 string. A present but
/// unreadable value reads as 0 (retired); `null` reads as absent.
pub(crate) fn parse_valid_to_value(value: &Value) -> Option<i64> {
    if value.is_null() {
        return None;
    }
    if let Some(i) = value.as_i64() {
        return Some(i);
    }
    if let Some(f) = value.as_f64().filter(|f| f.is_finite()) {
        return Some(f as i64);
    }
    if let Some(epoch) = value
        .as_str()
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|d| d.timestamp())
    {
        return Some(epoch);
    }
    Some(0)
}

/// A present `valid_to` as an epoch second, in whichever shape a writer
/// chose: integer, finite float (truncated), or RFC 3339 string. A present
/// but unreadable value reads as 0 (retired): an expiry nobody can parse
/// must not keep a row live on any surface.
pub(crate) fn parse_valid_to_epoch(metadata: &Value) -> Option<i64> {
    parse_valid_to_value(metadata.get("valid_to")?)
}

/// The expiry a row's metadata actually asserts at `now`: its `valid_to`, and
/// `min(valid_to, now)` when a supersede or explicit-retirement marker proves
/// the row retired with a `valid_to` present; a marker-only row with no
/// `valid_to` reads as epoch 0. A marker-only row must not stay live forever,
/// and an unreadable `valid_to` is fail-closed at epoch 0 by
/// [`parse_valid_to_epoch`].
///
/// Metadata-only by design: whether a row is published at all is generation
/// state, decided by the callers that pin generations, not by rewriting the
/// expiry this predicate reports. There is no "staged-effective" exception
/// here: staged rows are hidden by generation state (publish/promote), not by
/// `valid_to`/`effective_valid_to`. If a staged row must be hidden before
/// promotion, that decision belongs at the generation/staging boundary, not in
/// this metadata predicate.
pub(crate) fn effective_valid_to(metadata: &Value, now: i64) -> Option<i64> {
    let valid_to = parse_valid_to_epoch(metadata);
    if is_superseded(metadata) || explicit_retirement_marker(metadata) {
        Some(valid_to.map_or(0, |v| v.min(now)))
    } else {
        valid_to
    }
}

/// Whether `superseded_by` names a replacement: any value but null or a
/// blank string.
pub(super) fn is_superseded(metadata: &Value) -> bool {
    match metadata.get("superseded_by") {
        None | Some(Value::Null) => false,
        Some(Value::String(s)) => !s.trim().is_empty(),
        Some(_) => true,
    }
}
