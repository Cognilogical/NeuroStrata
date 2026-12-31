//! The per-namespace domain registry: a cache of the domain slugs a namespace
//! uses, kept current on the write path so a write can be checked with one
//! read instead of a scan.
//!
//! The registry row is a **cache, not the truth**: the namespace's own rows are
//! the truth. A stale cache is a miss, repaired by the reconcile below; it is
//! never a wrong acceptance. That is why the acceptance decision is made
//! *before* any registry write, and why a failed registry update is a warning
//! and never a rejection.

use crate::traits::{Embedder, MemoryPayload, VectorStore};
use chrono::Utc;
use serde_json::Value;
use std::sync::Arc;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AmbiguousRegistryRows {
    pub namespace: String,
    pub ids: Vec<String>,
}

impl std::fmt::Display for AmbiguousRegistryRows {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "ambiguous registry rows for namespace '{}': multiple candidates ({})",
            self.namespace,
            self.ids.join(", ")
        )
    }
}

impl std::error::Error for AmbiguousRegistryRows {}

pub(crate) fn is_ambiguous_registry_error(err: &anyhow::Error) -> bool {
    err.chain()
        .any(|c| c.downcast_ref::<AmbiguousRegistryRows>().is_some())
}

/// Stable, client-safe classification for registry lookup/read failures.
pub(crate) fn registry_error_code(err: &anyhow::Error) -> &'static str {
    if is_ambiguous_registry_error(err) {
        "AMBIGUOUS_REGISTRY_ROWS"
    } else {
        "STORE_ERROR"
    }
}

pub(crate) fn registry_error_message(namespace: &str, err: &anyhow::Error) -> String {
    if is_ambiguous_registry_error(err) {
        format!("AMBIGUOUS_REGISTRY_ROWS: ambiguous registry rows for namespace '{namespace}'")
    } else {
        format!("STORE_ERROR: registry row unreadable for namespace '{namespace}'")
    }
}

/// Preserve ambiguity classification but strip raw store/backend details.
pub(crate) fn sanitize_registry_error(namespace: &str, err: anyhow::Error) -> anyhow::Error {
    if let Some(ambig) = err
        .chain()
        .find_map(|c| c.downcast_ref::<AmbiguousRegistryRows>())
    {
        return anyhow::Error::new(AmbiguousRegistryRows {
            namespace: ambig.namespace.clone(),
            ids: ambig.ids.clone(),
        });
    }
    anyhow::anyhow!("STORE_ERROR: registry row unreadable for namespace '{namespace}'")
}

/// One registry row per namespace. The id is a deterministic UUID because the
/// mesh skips any row whose id is not a parseable UUID.
pub fn registry_row_id(namespace: &str) -> String {
    uuid::Uuid::new_v5(
        &uuid::Uuid::NAMESPACE_OID,
        format!("neurostrata:domain_registry:{namespace}").as_bytes(),
    )
    .to_string()
}

pub fn registry_content(namespace: &str) -> String {
    format!("Domain registry for {namespace}")
}

/// True only for a metadata carrying `domain_registry` — the registry row's
/// mark. Nothing else in the store declares that key.
pub fn is_registry_row(metadata: &Value) -> bool {
    metadata.get("domain_registry").is_some()
}

/// True when the stored row carries a registry identity: the metadata mark, or
/// the legacy canonical-id shape (the derived id holding the generated
/// registry content). The canonical id alone is not trusted.
pub(crate) fn is_registry_row_payload(id: &str, namespace: &str, payload: &MemoryPayload) -> bool {
    is_registry_row(&payload.metadata)
        || (id == registry_row_id(namespace) && payload.content == registry_content(namespace))
}

/// Archived, retired (`valid_to`), and mesh-conflicting rows are inactive for
/// index/catalog authority. This is the shared read predicate used by the
/// ontology index, catalog authority, and active registry selection.
pub(crate) fn index_row_is_inactive(metadata: &Value, now_ts: i64) -> bool {
    crate::lexical::archived_flag(metadata)
        || crate::store::ladybug::is_retired_at(metadata, now_ts)
        || crate::synaptic_mesh::conflict::is_conflicting_metadata(metadata)
}

/// Which registry row a caller is asking for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RegistryLookupMode {
    /// Catalog/index authority: only a live registry row counts.
    Active { now_ts: i64 },
    /// Plain readers and in-place writers: the stored canonical row counts
    /// regardless of shape or activity, and a relocated marked row is found
    /// even when it is inactive.
    Stored,
}

/// Shared pure registry-row selector for the VectorStore and in-connection
/// lookups. Canonical id wins when it qualifies in `mode`; otherwise a single
/// metadata-marked noncanonical row is accepted. Two or more marked rows are
/// ambiguous and refused with their sorted ids instead of picking the lowest.
pub(crate) fn select_registry_row(
    namespace: &str,
    canonical_id: &str,
    rows: impl IntoIterator<Item = (String, MemoryPayload)>,
    mode: RegistryLookupMode,
) -> anyhow::Result<Option<(String, MemoryPayload)>> {
    let mut canonical = None;
    let mut marked: std::collections::BTreeMap<String, MemoryPayload> =
        std::collections::BTreeMap::new();
    for (id, payload) in rows {
        if id == canonical_id {
            match mode {
                RegistryLookupMode::Active { now_ts } => {
                    if is_registry_row_payload(&id, namespace, &payload)
                        && !index_row_is_inactive(&payload.metadata, now_ts)
                    {
                        canonical = Some((id, payload));
                    }
                }
                RegistryLookupMode::Stored => canonical = Some((id, payload)),
            }
            continue;
        }
        let qualifies = match mode {
            RegistryLookupMode::Active { now_ts } => {
                is_registry_row(&payload.metadata)
                    && !index_row_is_inactive(&payload.metadata, now_ts)
            }
            RegistryLookupMode::Stored => is_registry_row(&payload.metadata),
        };
        if qualifies {
            marked.entry(id).or_insert(payload);
        }
    }
    if let Some(row) = canonical {
        return Ok(Some(row));
    }
    if marked.len() > 1 {
        let ids: Vec<String> = marked.keys().cloned().collect();
        return Err(anyhow::Error::new(AmbiguousRegistryRows {
            namespace: namespace.to_string(),
            ids,
        }));
    }
    Ok(marked.into_iter().next())
}

async fn find_registry_row_in_mode(
    store: &dyn VectorStore,
    namespace: &str,
    mode: RegistryLookupMode,
) -> anyhow::Result<Option<(String, Vec<f32>, MemoryPayload)>> {
    let canonical_id = registry_row_id(namespace);
    if let Some((vector, payload)) = store.get(namespace, &canonical_id).await? {
        let canonical = (canonical_id.clone(), payload);
        if let Some((id, payload)) =
            select_registry_row(namespace, &canonical_id, [canonical], mode)?
        {
            return Ok(Some((id, vector, payload)));
        }
    }
    // Bounded miss lookup: scoped marked-registry query (no full namespace list).
    // Limit 2 is enough to detect ambiguity deterministically; rows are ordered by id.
    let rows = store.list_marked_registry_rows(namespace, 2).await?;
    let candidates = rows
        .into_iter()
        .filter(|row| row.id != canonical_id)
        .map(|row| (row.id, row.payload));
    let Some((id, _listed_payload)) =
        select_registry_row(namespace, &canonical_id, candidates, mode)?
    else {
        return Ok(None);
    };
    let Some((vector, stored_payload)) = store.get(namespace, &id).await? else {
        return Ok(None);
    };
    let verified = select_registry_row(
        namespace,
        &canonical_id,
        [(id.clone(), stored_payload)],
        mode,
    )?;
    let Some((id, payload)) = verified else {
        return Ok(None);
    };
    Ok(Some((id, vector, payload)))
}

/// Locate the namespace's stored registry row for plain readers and in-place
/// writers: the canonical derived id counts regardless of shape or activity,
/// otherwise a single metadata-marked relocated row is returned. This is what
/// keeps cache/doctor/insight writes from overwriting or duplicating an
/// existing inactive or legacy-shaped canonical row.
pub(crate) async fn find_stored_registry_row(
    store: &dyn VectorStore,
    namespace: &str,
) -> anyhow::Result<Option<(String, Vec<f32>, MemoryPayload)>> {
    find_registry_row_in_mode(store, namespace, RegistryLookupMode::Stored).await
}

/// Locate the namespace's active registry row for scope/governance readers.
/// An archived/retired/conflicting canonical row must not win over an active
/// relocated/marked row, so this uses [`RegistryLookupMode::Active`].
pub(crate) async fn find_active_registry_row(
    store: &dyn VectorStore,
    namespace: &str,
    now_ts: i64,
) -> anyhow::Result<Option<(String, Vec<f32>, MemoryPayload)>> {
    find_registry_row_in_mode(store, namespace, RegistryLookupMode::Active { now_ts }).await
}

/// The registry row's domains, sorted and deduplicated. An absent or malformed
/// shape reads as an empty list rather than an error: the cache is not truth.
pub fn registry_domains(metadata: &Value) -> Vec<String> {
    let domains: Vec<String> = metadata
        .get("domain_registry")
        .and_then(|registry| registry.get("domains"))
        .and_then(|domains| domains.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|value| {
                    if let Some(s) = value.as_str() {
                        Some(s.to_string())
                    } else {
                        value
                            .get("slug")
                            .and_then(|s| s.as_str())
                            .map(|s| s.to_string())
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    sorted_unique(domains)
}

/// Registry domains as v2 entries (slug/parent/aliases/concept_iri), with v1
/// backwards compat (strings map to {slug, parent: null, aliases: [], concept_iri: null}).
pub fn registry_domain_entries(metadata: &Value) -> Vec<Value> {
    let arr = metadata
        .get("domain_registry")
        .and_then(|registry| registry.get("domains"))
        .and_then(|domains| domains.as_array())
        .cloned()
        .unwrap_or_default();
    let mut out = Vec::new();
    for v in arr {
        if let Some(s) = v.as_str() {
            out.push(serde_json::json!({
                "slug": s,
                "parent": serde_json::Value::Null,
                "aliases": [],
                "concept_iri": serde_json::Value::Null,
            }));
        } else if v.is_object() {
            let slug = v.get("slug").and_then(|s| s.as_str()).unwrap_or("");
            let parent = v.get("parent").cloned().unwrap_or(serde_json::Value::Null);
            let aliases = v.get("aliases").cloned().unwrap_or(serde_json::json!([]));
            let concept_iri = v
                .get("concept_iri")
                .cloned()
                .unwrap_or(serde_json::Value::Null);
            out.push(serde_json::json!({
                "slug": slug,
                "parent": parent,
                "aliases": aliases,
                "concept_iri": concept_iri,
            }));
        }
    }
    out
}

/// The registry row's metadata. `eligibility: private` keeps the namespace's
/// vocabulary out of the mesh: it is namespace-local, so it never travels.
pub fn registry_metadata(domains: &[String]) -> Value {
    serde_json::json!({
        "domain_registry": { "domains": sorted_unique(domains.to_vec()) },
        "eligibility": "private",
    })
}

/// Build a v2 registry metadata object from structured domain entries.
pub fn registry_metadata_v2(entries: &[Value]) -> Value {
    let mut normalized: Vec<Value> = entries
        .iter()
        .map(|entry| {
            serde_json::json!({
                "slug": entry.get("slug").cloned().unwrap_or(serde_json::Value::Null),
                "parent": entry.get("parent").cloned().unwrap_or(serde_json::Value::Null),
                "aliases": entry.get("aliases").cloned().unwrap_or(serde_json::json!([])),
                "concept_iri": entry.get("concept_iri").cloned().unwrap_or(serde_json::Value::Null),
            })
        })
        .collect();
    normalized.sort_by(|a, b| {
        let sa = a.get("slug").and_then(|v| v.as_str()).unwrap_or("");
        let sb = b.get("slug").and_then(|v| v.as_str()).unwrap_or("");
        sa.cmp(sb)
    });
    serde_json::json!({
        "domain_registry": {
            "version": 2,
            "domains": normalized,
        },
        "eligibility": "private",
    })
}

/// Validate a list of v2 domain entries. Returns Ok(()) on a valid DAG.
pub fn validate_domain_entries(entries: &[Value]) -> Result<(), String> {
    let mut slugs: Vec<String> = Vec::new();
    let mut parent_of: std::collections::HashMap<String, Option<String>> =
        std::collections::HashMap::new();

    for (idx, entry) in entries.iter().enumerate() {
        let obj = entry
            .as_object()
            .ok_or_else(|| format!("entry {} must be an object", idx))?;
        let slug = obj
            .get("slug")
            .and_then(|v| v.as_str())
            .ok_or_else(|| format!("entry {} is missing a string 'slug'", idx))?;
        if slug.trim().is_empty() {
            return Err(format!("entry {} has an empty slug", idx));
        }
        let normalized = crate::domain::normalize_domain_slug(slug)
            .ok_or_else(|| format!("entry {} slug '{}' does not normalize", idx, slug))?;
        if normalized != slug {
            return Err(format!(
                "entry {} slug '{}' is not normalized (expected '{}')",
                idx, slug, normalized
            ));
        }
        if slugs.contains(&slug.to_string()) {
            return Err(format!("duplicate slug '{}'", slug));
        }

        let parent = match obj.get("parent") {
            None | Some(serde_json::Value::Null) => None,
            Some(serde_json::Value::String(s)) => {
                if s.trim().is_empty() {
                    return Err(format!("entry {} has an empty parent", idx));
                }
                let pnorm = crate::domain::normalize_domain_slug(s)
                    .ok_or_else(|| format!("entry {} parent '{}' does not normalize", idx, s))?;
                if pnorm != *s {
                    return Err(format!(
                        "entry {} parent '{}' is not normalized (expected '{}')",
                        idx, s, pnorm
                    ));
                }
                Some(s.clone())
            }
            Some(_) => return Err(format!("entry {} parent must be a string or null", idx)),
        };

        let aliases = obj.get("aliases").cloned().unwrap_or(serde_json::json!([]));
        let aliases = aliases
            .as_array()
            .ok_or_else(|| format!("entry {} aliases must be an array", idx))?;
        for (ai, alias) in aliases.iter().enumerate() {
            let a = alias
                .as_str()
                .ok_or_else(|| format!("entry {} alias {} must be a string", idx, ai))?;
            if a.trim().is_empty() {
                return Err(format!("entry {} has an empty alias", idx));
            }
        }

        let concept_iri = obj
            .get("concept_iri")
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        match concept_iri {
            serde_json::Value::Null => {}
            serde_json::Value::String(_) => {}
            _ => {
                return Err(format!(
                    "entry {} concept_iri must be a string or null",
                    idx
                ))
            }
        }

        slugs.push(slug.to_string());
        parent_of.insert(slug.to_string(), parent);
    }

    // Parent references must resolve to a declared slug.
    for (slug, parent) in &parent_of {
        if let Some(p) = parent {
            if !slugs.contains(p) {
                return Err(format!(
                    "parent '{}' of '{}' is not a declared slug",
                    p, slug
                ));
            }
        }
    }

    // Cycle detection.
    for start in &slugs {
        let mut seen = std::collections::HashSet::new();
        let mut cur = Some(start.clone());
        while let Some(node) = cur {
            if !seen.insert(node.clone()) {
                return Err(format!("cycle detected in domain DAG at '{}'", node));
            }
            cur = parent_of.get(&node).cloned().flatten();
            if let Some(next) = &cur {
                if !slugs.contains(next) {
                    break;
                }
            }
        }
    }

    // Aliases must be unique across the namespace (case-folded AND slug-normalized),
    // and must not collide with any slug.
    let mut seen_aliases = std::collections::BTreeSet::new();
    let mut seen_alias_normalized = std::collections::BTreeSet::new();
    // Collect slugs for collision check.
    let slug_set: std::collections::BTreeSet<String> = slugs.iter().cloned().collect();
    let slug_normalized_set: std::collections::BTreeSet<String> = slugs
        .iter()
        .filter_map(|s| crate::domain::normalize_domain_slug(s))
        .collect();
    for entry in entries {
        if let Some(arr) = entry.get("aliases").and_then(|v| v.as_array()) {
            for alias in arr {
                if let Some(s) = alias.as_str() {
                    let lower = s.to_lowercase();
                    if !seen_aliases.insert(lower.clone()) {
                        return Err(format!(
                            "alias '{}' collides with an existing alias (case-folded)",
                            s
                        ));
                    }
                    // slug-normalized collision
                    if let Some(norm) = crate::domain::normalize_domain_slug(s) {
                        if slug_set.contains(&norm) || slug_normalized_set.contains(&norm) {
                            return Err(format!("alias '{}' collides with slug '{}'", s, norm));
                        }
                        if !seen_alias_normalized.insert(norm.clone()) {
                            return Err(format!(
                                "alias '{}' collides with an existing alias (normalized)",
                                s
                            ));
                        }
                    }
                    // case-folded alias vs slug
                    if slug_set.iter().any(|sl| sl.to_lowercase() == lower) {
                        return Err(format!("alias '{}' collides with slug '{}'", s, s));
                    }
                }
            }
        }
    }

    Ok(())
}

/// The outcome of the write-path check. `warning` is for the caller and is
/// never a rejection.
pub struct DomainCheck {
    /// The domain list the cache must hold after this write, or None when the
    /// cache is already current.
    pub cache: Option<Vec<String>>,
    /// A warning for the caller. Never a rejection.
    pub warning: Option<String>,
}

/// Decide whether `raw_domain` may be written in `namespace`, in the order the
/// design fixes: a non-string is rejected, a slugless string is ungoverned, an
/// absent registry bootstraps, a cache hit is free, and only then do the
/// reconcile and `register_domain` run.
pub async fn check_domain(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    raw_domain: &Value,
    register_domain: bool,
) -> Result<DomainCheck, String> {
    // F9: accept string | string[].
    let raws: Vec<String> = match raw_domain {
        Value::String(s) => vec![s.clone()],
        Value::Array(arr) => arr
            .iter()
            .filter_map(|v| v.as_str().map(|s| s.to_string()))
            .collect(),
        _ => {
            let registered = read_domains(store, namespace).await.unwrap_or_default();
            return Err(non_string_rejection(namespace, raw_domain, &registered));
        }
    };
    // If array contained non-strings, reject.
    if let Value::Array(arr) = raw_domain {
        if arr.iter().any(|v| !v.is_string()) {
            let registered = read_domains(store, namespace).await.unwrap_or_default();
            return Err(non_string_rejection(namespace, raw_domain, &registered));
        }
    }

    let mut slugs: Vec<String> = Vec::new();
    for raw in &raws {
        match crate::domain::normalize_domain_slug(raw) {
            Some(slug) => slugs.push(slug),
            None => { /* ungoverned slug; skip registration but not rejection */ }
        }
    }
    slugs = sorted_unique(slugs);

    if slugs.is_empty() {
        return Ok(ungoverned());
    }

    let now_ts = chrono::Utc::now().timestamp();
    let cached = match find_active_registry_row(store.as_ref(), namespace, now_ts).await {
        Ok(Some((_, _, payload))) => Some(registry_domains(&payload.metadata)),
        Ok(None) => None,
        Err(e) => {
            return Err(format!(
                "ERROR [DOMAIN]: {}. Nothing was written.",
                registry_error_message(namespace, &e)
            ))
        }
    };

    let cached = match cached {
        None => {
            let mut seeded = derived_domains(store, namespace).await?;
            seeded.extend(slugs.clone());
            return Ok(DomainCheck {
                cache: Some(sorted_unique(seeded)),
                warning: None,
            });
        }
        Some(cached) => cached,
    };

    // Check if all slugs are cached.
    let missing: Vec<String> = slugs
        .iter()
        .filter(|s| !cached.contains(s))
        .cloned()
        .collect();
    if missing.is_empty() {
        return Ok(ungoverned());
    }

    // Reconcile: derive from rows.
    let derived = derived_domains(store, namespace).await?;
    let still_missing: Vec<String> = missing
        .iter()
        .filter(|s| !derived.contains(s))
        .cloned()
        .collect();
    if still_missing.is_empty() {
        let mut repaired = cached;
        repaired.extend(slugs.clone());
        return Ok(DomainCheck {
            cache: Some(sorted_unique(repaired)),
            warning: None,
        });
    }

    if register_domain {
        let mut accepted = cached;
        accepted.extend(slugs.clone());
        return Ok(DomainCheck {
            cache: Some(sorted_unique(accepted)),
            warning: None,
        });
    }

    Err(rejection(namespace, &still_missing[0], &cached))
}

/// Build an updated `domain_registry` `MemoryPayload` merging `new_slugs` into the
/// existing registry payload's metadata while preserving any existing v2 domain
/// entries and unrelated metadata keys (including inactive marks such as
/// `archived`/`valid_to`/`superseded_by`). When `existing` is `Some`, the
/// existing payload's content/user_id/memory_type/agent_name/location/
/// location_lines are preserved and only metadata is merged; when `None`, a fresh
/// canonical registry payload is created.
pub fn build_merged_registry_payload(
    namespace: &str,
    existing: Option<&MemoryPayload>,
    new_slugs: &[String],
) -> MemoryPayload {
    let existing_meta = existing
        .map(|p| p.metadata.clone())
        .unwrap_or_else(|| serde_json::json!({}));
    let existing_domains_slugs: Vec<String> = if existing_meta.get("domain_registry").is_some() {
        registry_domain_entries(&existing_meta)
            .iter()
            .filter_map(|e| {
                e.get("slug")
                    .and_then(|s| s.as_str())
                    .map(|s| s.to_string())
            })
            .collect()
    } else {
        vec![]
    };
    let is_v2 = existing.is_none()
        || existing_meta
            .get("domain_registry")
            .and_then(|r| r.get("version"))
            .and_then(|v| v.as_u64())
            == Some(2)
        || existing_meta
            .get("domain_registry")
            .and_then(|r| r.get("domains"))
            .and_then(|d| d.as_array())
            .map(|a| a.iter().any(|v| v.is_object()))
            .unwrap_or(false);

    let mut wanted_slugs = merge(&existing_domains_slugs, new_slugs);
    let v1_slugs = registry_domains(&existing_meta);
    wanted_slugs = merge(&wanted_slugs, &v1_slugs);

    let mut meta = existing_meta.clone();
    if !meta.is_object() {
        meta = serde_json::json!({});
    }
    if let Some(obj) = meta.as_object_mut() {
        if is_v2
            || obj
                .get("domain_registry")
                .and_then(|r| r.get("domains"))
                .and_then(|d| d.as_array())
                .map(|a| a.iter().any(|v| v.is_object()))
                .unwrap_or(false)
        {
            let mut entries = registry_domain_entries(&existing_meta);
            for slug in &wanted_slugs {
                if !entries
                    .iter()
                    .any(|e| e.get("slug").and_then(|s| s.as_str()) == Some(slug.as_str()))
                {
                    entries.push(serde_json::json!({
                        "slug": slug,
                        "parent": serde_json::Value::Null,
                        "aliases": [],
                        "concept_iri": serde_json::Value::Null,
                    }));
                }
            }
            entries.sort_by(|a, b| {
                let sa = a.get("slug").and_then(|v| v.as_str()).unwrap_or("");
                let sb = b.get("slug").and_then(|v| v.as_str()).unwrap_or("");
                sa.cmp(sb)
            });
            let v2meta = registry_metadata_v2(&entries);
            if let Some(dr) = v2meta.get("domain_registry").cloned() {
                obj.insert("domain_registry".to_string(), dr);
            }
            obj.insert("eligibility".to_string(), serde_json::json!("private"));
        } else {
            let v1meta = registry_metadata(&wanted_slugs);
            if let Some(dr) = v1meta.get("domain_registry").cloned() {
                obj.insert("domain_registry".to_string(), dr);
            }
            obj.insert("eligibility".to_string(), serde_json::json!("private"));
        }
    }

    if let Some(existing) = existing {
        let mut p = existing.clone();
        p.metadata = meta;
        p
    } else {
        MemoryPayload {
            content: registry_content(namespace),
            user_id: "system".to_string(),
            memory_type: "fact".to_string(),
            agent_name: None,
            location: String::new(),
            location_lines: String::new(),
            metadata: meta,
        }
    }
}

/// Serializes every read-modify-write of a registry row in this process.
/// A `tokio` mutex (guards are held across awaits) and not reentrant: a
/// function that holds it must not call another function that takes it.
///
/// Non-CAS merge writers (domain slugs, project root, doctor state, insights)
/// rely on this lock alone for their no-lost-update guarantee: a CAS
/// fingerprint check detects a changed head, it does not serialize a
/// read→mutate→commit against another writer. `concurrent_write_registry_is_serialized_no_lost_update_p3c`
/// exercises the invariant.
pub(crate) static REGISTRY_ROW_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
/// across awaits, so this is a `tokio` mutex). `None` on success; `Some(warning)`
/// when the cache did not stick -- the write it belongs to has already been
/// accepted, so a cache failure is never a rejection.
pub async fn write_registry(
    store: &Arc<dyn VectorStore>,
    emb: &Arc<dyn Embedder>,
    namespace: &str,
    domains: &[String],
) -> Option<String> {
    let _guard = REGISTRY_ROW_LOCK.lock().await;
    write_registry_locked(store, emb, namespace, domains).await
}

/// Read-merge-write assuming the caller already holds `REGISTRY_ROW_LOCK`.
/// A completion holds it from before-image capture through commit so a
/// rollback cannot restore a snapshot over another writer's domain.
pub(crate) async fn write_registry_locked(
    store: &Arc<dyn VectorStore>,
    emb: &Arc<dyn Embedder>,
    namespace: &str,
    domains: &[String],
) -> Option<String> {
    let canonical_id = registry_row_id(namespace);
    // Read existing row (metadata + vector) for merge. Fail the write on a
    // read error: merging `wanted_slugs` into an empty "existing" would
    // overwrite the registry and clobber existing domain slugs.
    let found = match find_stored_registry_row(store.as_ref(), namespace).await {
        Ok(row) => row,
        Err(e) => {
            return Some(format!(
                "ERROR [DOMAIN]: {}. Nothing was written.",
                registry_error_message(namespace, &e)
            ))
        }
    };
    let mut registry_id = found
        .as_ref()
        .map(|(id, _, _)| id.clone())
        .unwrap_or_else(|| canonical_id.clone());
    let existing = found.map(|(_, vector, payload)| (vector, payload));
    let existing_meta = existing
        .as_ref()
        .map(|(_, p)| p.metadata.clone())
        .unwrap_or(serde_json::json!({}));
    let existing_domains_slugs: Vec<String> = if existing_meta.get("domain_registry").is_some() {
        // v2 entries -> slugs; v1 -> strings
        registry_domain_entries(&existing_meta)
            .iter()
            .filter_map(|e| {
                e.get("slug")
                    .and_then(|s| s.as_str())
                    .map(|s| s.to_string())
            })
            .collect()
    } else {
        vec![]
    };

    let mut wanted_slugs = merge(&existing_domains_slugs, domains);
    // Also include v1 registry_domains if present (backward compat).
    let v1_slugs = registry_domains(&existing_meta);
    wanted_slugs = merge(&wanted_slugs, &v1_slugs);

    // Embed only when there is no usable existing vector: a fresh registry row
    // needs a vector, but cache-refresh writes reuse the stored one.
    let needs_embed = existing.as_ref().map(|(v, _)| v.is_empty()).unwrap_or(true);
    let vector = if needs_embed {
        match emb.embed(&registry_content(namespace)).await {
            Ok(vector) => vector,
            Err(e) => return Some(format!("the registry content could not be embedded: {}", e)),
        }
    } else {
        // Never read on that path; vec_to_use clones the stored vector.
        Vec::new()
    };

    // At most three attempts. Each retry starts from a fresh read: a
    // concurrent writer may have merged another field (project_root,
    // doctor_state) or domain into the row, and writing our stale copy over
    // it would lose their update.
    let mut base = existing;
    for attempt in 0..3 {
        if attempt > 0 {
            match find_stored_registry_row(store.as_ref(), namespace).await {
                Ok(found) => {
                    base = found.map(|(id, vector, payload)| {
                        registry_id = id;
                        (vector, payload)
                    });
                    if base.is_none() {
                        // A concurrent writer deleted the row between the
                        // write and this re-read: this attempt is again a
                        // first write, so it targets the canonical id rather
                        // than the vanished row's id.
                        registry_id = canonical_id.clone();
                    }
                }
                Err(e) => return Some(format!("the registry row could not be re-read: {}", e)),
            }
            if let Some((_, p)) = &base {
                let entry_slugs: Vec<String> = registry_domain_entries(&p.metadata)
                    .iter()
                    .filter_map(|e| {
                        e.get("slug")
                            .and_then(|s| s.as_str())
                            .map(|s| s.to_string())
                    })
                    .collect();
                wanted_slugs = merge(&wanted_slugs, &entry_slugs);
                wanted_slugs = merge(&wanted_slugs, &registry_domains(&p.metadata));
            }
        }
        // One payload builder for every registry writer: preserves the stored
        // payload fields and inactive marks, and creates fresh rows with the v2
        // metadata shape.
        let payload =
            build_merged_registry_payload(namespace, base.as_ref().map(|(_, p)| p), &wanted_slugs);
        let meta = payload.metadata.clone();

        // The registry's SHACL document is the namespace's highest-priority
        // shapes source: refuse the refresh rather than persist one the catalog
        // cannot parse within bounds. The row is a cache, so a refused write
        // leaves the previous row intact and the next write reconciles it.
        if let Err(err) = crate::store::ontology_catalog::validate_registry_shacl_source(
            namespace,
            &registry_id,
            &meta,
        ) {
            return Some(format!(
                "ERROR [ONTOLOGY]: the registry SHACL document is invalid ({}): {}. The registry row was not updated.",
                err.code, err.message
            ));
        }
        // vector reuse if existing
        let vec_to_use = base
            .as_ref()
            .map(|(v, _)| v.clone())
            .unwrap_or_else(|| vector.clone());
        if let Err(e) = store
            .upsert(namespace, &registry_id, vec_to_use, payload)
            .await
        {
            return Some(format!("the registry row could not be written: {}", e));
        }
        match store.get(namespace, &registry_id).await {
            Ok(Some((_, landed))) => {
                let landed_slugs: Vec<String> = if landed
                    .metadata
                    .get("domain_registry")
                    .and_then(|r| r.get("domains"))
                    .and_then(|d| d.as_array())
                    .map(|a| a.iter().any(|v| v.is_object()))
                    .unwrap_or(false)
                {
                    registry_domain_entries(&landed.metadata)
                        .iter()
                        .filter_map(|e| {
                            e.get("slug")
                                .and_then(|s| s.as_str())
                                .map(|s| s.to_string())
                        })
                        .collect()
                } else {
                    registry_domains(&landed.metadata)
                };
                if wanted_slugs.iter().all(|slug| landed_slugs.contains(slug)) {
                    return None;
                }
                wanted_slugs = merge(&landed_slugs, &wanted_slugs);
            }
            Ok(None) => {
                return Some(
                    "the registry row did not stick: it is absent after the write".to_string(),
                )
            }
            Err(e) => return Some(format!("the registry row could not be re-read: {}", e)),
        }
    }

    Some(
        "the registry row was rewritten under us on all three attempts; it is a cache and the next write reconciles it"
            .to_string(),
    )
}

/// The number of domains the cache holds (0 when the row is absent). Task 7's
/// `single_domain_bypasses` counter reads this.
pub async fn registry_domain_count(store: &Arc<dyn VectorStore>, namespace: &str) -> usize {
    match find_stored_registry_row(store.as_ref(), namespace).await {
        Ok(Some((_, _, payload))) => registry_domains(&payload.metadata).len(),
        Ok(None) => 0,
        Err(e) => {
            tracing::warn!("registry_domain_count failed for '{namespace}': {e}");
            0
        }
    }
}

fn ungoverned() -> DomainCheck {
    DomainCheck {
        cache: None,
        warning: None,
    }
}

async fn read_domains(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
) -> Result<Vec<String>, String> {
    let now_ts = chrono::Utc::now().timestamp();
    match find_active_registry_row(store.as_ref(), namespace, now_ts).await {
        Ok(Some((_, _, payload))) => Ok(registry_domains(&payload.metadata)),
        Ok(None) => Ok(Vec::new()),
        Err(e) => Err(registry_error_message(namespace, &e)),
    }
}

/// The slugs the namespace's own rows carry, through the same normalizer the
/// write path applies. This is the truth the cache approximates.
async fn derived_domains(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
) -> Result<Vec<String>, String> {
    let rows = store.list(namespace, None, None).await.map_err(|e| {
        format!(
            "ERROR [DOMAIN]: the rows of namespace '{}' could not be listed: {}. Nothing was written.",
            namespace, e
        )
    })?;
    let domains: Vec<String> = rows
        .iter()
        .filter(|row| !is_registry_row_payload(&row.id, namespace, &row.payload))
        .flat_map(|row| crate::domain::domain_keys(&row.payload.metadata))
        .collect();
    Ok(sorted_unique(domains))
}

fn rejection(namespace: &str, slug: &str, registered: &[String]) -> String {
    let registered = serde_json::to_string(registered).unwrap_or_else(|_| "[]".to_string());
    format!(
        "ERROR [DOMAIN]: domain '{}' is not registered in namespace '{}'.\nRegistered domains: {}. Use one of those, or pass\nregister_domain: true if '{}' is a genuinely new domain.",
        slug, namespace, registered, slug
    )
}

fn non_string_rejection(namespace: &str, raw: &Value, registered: &[String]) -> String {
    let registered = serde_json::to_string(registered).unwrap_or_else(|_| "[]".to_string());
    format!(
        "ERROR [DOMAIN]: domain {} is not a string in namespace '{}'.\nRegistered domains: {}. A domain must be a string; a non-string value is rejected rather than guessed at.",
        raw, namespace, registered
    )
}

fn sorted_unique(mut domains: Vec<String>) -> Vec<String> {
    domains.sort();
    domains.dedup();
    domains
}

fn merge(left: &[String], right: &[String]) -> Vec<String> {
    let mut merged = left.to_vec();
    merged.extend(right.iter().cloned());
    sorted_unique(merged)
}

/// Cache `project_root` into the namespace's registry row (best-effort).
///
/// Updates the existing row in place (reusing its vector) so no re-embedding
/// is needed. If no row exists and an embedder is provided, creates one with
/// an empty domain list. Never fails loudly: a missing cache is a miss, not
/// an error.
pub async fn cache_project_root(
    store: &Arc<dyn VectorStore>,
    emb: Option<&Arc<dyn Embedder>>,
    namespace: &str,
    project_root: &str,
) -> bool {
    let _guard = REGISTRY_ROW_LOCK.lock().await;
    cache_project_root_locked(store, emb, namespace, project_root).await
}

/// Like [`cache_project_root`], but a namespace whose root a marker names is
/// left alone: only the marker's writers change that root. An unreadable
/// marker is no reason to overwrite a root that may be right, so it is a
/// no-op too (one warning). The checks run under the row lock, so a marker
/// writer that sets the cached root between them and the write is seen.
pub async fn cache_project_root_unless_marked(
    store: &Arc<dyn VectorStore>,
    emb: Option<&Arc<dyn Embedder>>,
    namespace: &str,
    project_root: &str,
) {
    let _guard = REGISTRY_ROW_LOCK.lock().await;
    match crate::root_marker::find_root_marker(std::path::Path::new(project_root)) {
        Ok(Some(found)) if found.config.namespace.eq_ignore_ascii_case(namespace) => return,
        Err((path, reason)) => {
            tracing::warn!(
                "root marker {} is unreadable ({reason}); the cached project_root of '{namespace}' was left as it is",
                path.display()
            );
            return;
        }
        _ => {}
    }
    // A caller outside the marked checkout (a second clone without the
    // marker, a scratch folder) must not move a root the marker pinned.
    match cached_project_root(store, namespace).await {
        Ok(Some(cached)) => {
            let cached = std::path::Path::new(&cached);
            if cached.is_dir() {
                match crate::root_marker::find_root_marker(cached) {
                    Ok(Some(found)) if found.config.namespace.eq_ignore_ascii_case(namespace) => {
                        return
                    }
                    Err((path, reason)) => {
                        tracing::warn!(
                            "root marker {} is unreadable ({reason}); the cached project_root of '{namespace}' was left as it is",
                            path.display()
                        );
                        return;
                    }
                    _ => {}
                }
            }
        }
        Ok(None) => {}
        Err(e) => {
            tracing::warn!("{e}; the cached project_root of '{namespace}' was left as it is");
            return;
        }
    }
    cache_project_root_locked(store, emb, namespace, project_root).await;
}

/// Set the namespace's cached root to `root` (for the marker's writers). A
/// root inside a linked worktree is stored in its main checkout's spelling.
/// `false` when the row could not be written (or is missing and there is no
/// embedder to create it).
pub async fn set_project_root(
    store: &Arc<dyn VectorStore>,
    emb: Option<&Arc<dyn Embedder>>,
    namespace: &str,
    root: &std::path::Path,
) -> bool {
    let spelled = crate::root_marker::in_main_checkout(root);
    cache_project_root(store, emb, namespace, &spelled.to_string_lossy()).await
}

async fn cache_project_root_locked(
    store: &Arc<dyn VectorStore>,
    emb: Option<&Arc<dyn Embedder>>,
    namespace: &str,
    project_root: &str,
) -> bool {
    let (registry_id, vector, mut payload) =
        match find_stored_registry_row(store.as_ref(), namespace).await {
            Ok(Some(found)) => found,
            Ok(None) => {
                let Some(emb) = emb else { return false };
                let content = registry_content(namespace);
                let vector = match emb.embed(&content).await {
                    Ok(v) => v,
                    Err(e) => {
                        tracing::warn!("cache_project_root embed failed for '{namespace}': {e}");
                        return false;
                    }
                };
                (
                    registry_row_id(namespace),
                    vector,
                    MemoryPayload {
                        content,
                        user_id: "system".to_string(),
                        memory_type: "fact".to_string(),
                        agent_name: None,
                        location: String::new(),
                        location_lines: String::new(),
                        metadata: registry_metadata(&[]),
                    },
                )
            }
            Err(e) => {
                tracing::warn!("registry row read failed for '{namespace}': {e}");
                return false;
            }
        };
    if let Some(obj) = payload.metadata.as_object_mut() {
        obj.insert(
            "project_root".to_string(),
            serde_json::Value::String(project_root.to_string()),
        );
    }
    if let Err(e) = store.upsert(namespace, &registry_id, vector, payload).await {
        tracing::warn!("registry upsert failed for '{namespace}:{registry_id}': {e}");
        return false;
    }
    true
}

/// Prefer the namespace's active registry row; fall back to a stored
/// (archived/inactive) canonical row only when no active row exists.
async fn find_doctor_registry_row(
    store: &dyn VectorStore,
    namespace: &str,
) -> anyhow::Result<Option<(String, Vec<f32>, MemoryPayload)>> {
    let now_ts = chrono::Utc::now().timestamp();
    if let Some(active) = find_active_registry_row(store, namespace, now_ts).await? {
        return Ok(Some(active));
    }
    find_stored_registry_row(store, namespace).await
}

/// Merge `doctor_state` into the registry row, re-reading the row under the
/// row lock so a concurrent write to another field (project_root, domain
/// slugs) is kept. A missing row is left missing.
#[cfg(test)]
pub async fn write_doctor_state(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    doctor_state: Value,
) {
    let _guard = REGISTRY_ROW_LOCK.lock().await;
    let (registry_id, vector, mut payload) =
        match find_doctor_registry_row(store.as_ref(), namespace).await {
            Ok(Some(found)) => found,
            Ok(None) => return,
            Err(e) => {
                tracing::warn!("registry row read failed for '{namespace}': {e}");
                return;
            }
        };
    if let Some(obj) = payload.metadata.as_object_mut() {
        obj.insert("doctor_state".to_string(), doctor_state);
    }
    if let Err(e) = store.upsert(namespace, &registry_id, vector, payload).await {
        tracing::warn!("failed to persist doctor_state into {namespace}::{registry_id}: {e}");
    }
}

/// Merge `fields` into the row's `doctor_state` object (other doctor_state
/// keys and other row fields kept), under the row lock with a fresh read.
/// Returns the doctor_state as it was before, `Ok(None)` when there is no row
/// (left missing), or `Err` naming a failed read or write, so a caller can
/// report that the state was not recorded. A failed write still carries the
/// state the read found, so a caller compares against what was there.
pub async fn merge_doctor_state_fields(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    fields: serde_json::Map<String, Value>,
) -> Result<Option<Value>, DoctorStateMergeError> {
    let _guard = REGISTRY_ROW_LOCK.lock().await;
    let (registry_id, vector, mut payload) =
        match find_doctor_registry_row(store.as_ref(), namespace).await {
            Ok(Some(found)) => found,
            Ok(None) => return Ok(None),
            Err(e) => {
                tracing::warn!("registry row read failed for '{namespace}': {e}");
                return Err(DoctorStateMergeError {
                    previous: None,
                    error: format!("the registry row could not be read: {e}"),
                });
            }
        };
    let previous = payload
        .metadata
        .get("doctor_state")
        .cloned()
        .unwrap_or(Value::Null);
    let Some(obj) = payload.metadata.as_object_mut() else {
        // Writing the row back unchanged would not record the fields.
        return Err(DoctorStateMergeError {
            previous: Some(previous),
            error: "the registry row's metadata is not an object".to_string(),
        });
    };
    let mut state = match previous.clone() {
        Value::Null => serde_json::Map::new(),
        Value::Object(map) => map,
        _ => {
            return Err(DoctorStateMergeError {
                previous: Some(previous),
                error: "existing doctor_state is not an object; preserving it untouched"
                    .to_string(),
            });
        }
    };
    state.extend(fields);
    obj.insert("doctor_state".to_string(), Value::Object(state));
    if let Err(e) = store.upsert(namespace, &registry_id, vector, payload).await {
        tracing::warn!("failed to persist doctor_state into {namespace}::{registry_id}: {e}");
        return Err(DoctorStateMergeError {
            previous: Some(previous),
            error: format!("the registry row could not be written: {e}"),
        });
    }
    Ok(Some(previous))
}

/// Why [`merge_doctor_state_fields`] did not record the fields.
#[derive(Debug, PartialEq)]
pub struct DoctorStateMergeError {
    /// The doctor_state the read found (`Value::Null` when the row had
    /// none); `None` when the row could not be read.
    pub previous: Option<Value>,
    /// The failed read or write.
    pub error: String,
}

/// The `project_root` cached on the namespace's active registry row by
/// [`cache_project_root`]. A missing/inactive row or field is `Ok(None)`; a
/// failed or ambiguous store read is an error, so a caller can tell "no root"
/// from "unknown". Uses the active registry lookup so an archived canonical
/// row does not win over an active relocated/marked row (P2-1).
pub async fn cached_project_root(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
) -> anyhow::Result<Option<String>> {
    #[cfg(test)]
    crate::server::context_plan_benchmark_instrumentation::record_registry_root_read();

    let now_ts = chrono::Utc::now().timestamp();
    match find_active_registry_row(store.as_ref(), namespace, now_ts)
        .await
        .map_err(|e| sanitize_registry_error(namespace, e))?
    {
        Some((_, _, payload)) => Ok(payload
            .metadata
            .get("project_root")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)),
        None => Ok(None),
    }
}

static ENRICHMENT_MUTEX: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Start an enrichment run: acquire the per-namespace lock. Returns Err if already locked.
pub async fn enrichment_start(
    store: &Arc<dyn VectorStore>,
    emb: Option<&Arc<dyn Embedder>>,
    namespace: &str,
    holder_id: &str,
) -> Result<Value, String> {
    let _guard = ENRICHMENT_MUTEX.lock().await;
    // Lock order: enrichment first, then the row lock; never the reverse.
    let _row_guard = REGISTRY_ROW_LOCK.lock().await;
    let (registry_id, vector, mut payload) =
        match find_stored_registry_row(store.as_ref(), namespace).await {
            Ok(Some(found)) => found,
            Ok(None) => {
                let Some(emb) = emb else {
                    return Err("registry row missing and no embedder provided".to_string());
                };
                let content = registry_content(namespace);
                let vector = emb.embed(&content).await.map_err(|e| e.to_string())?;
                (
                    registry_row_id(namespace),
                    vector,
                    MemoryPayload {
                        content,
                        user_id: "system".to_string(),
                        memory_type: "fact".to_string(),
                        agent_name: None,
                        location: String::new(),
                        location_lines: String::new(),
                        metadata: registry_metadata(&[]),
                    },
                )
            }
            Err(e) => return Err(e.to_string()),
        };
    let state = enrichment_state(&payload.metadata);
    let running = state.get("state").and_then(|v| v.as_str()) == Some("running");
    let lock_holder = state
        .get("lock_holder")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let acquired_at = state
        .get("lock_acquired_at")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let stale = if running {
        match acquired_at.as_deref() {
            Some(ts) => chrono::DateTime::parse_from_rfc3339(ts)
                .map(|dt| (Utc::now() - dt.with_timezone(&Utc)).num_seconds() > 30 * 60)
                .unwrap_or(true),
            None => true,
        }
    } else {
        false
    };

    if running && !stale {
        return Ok(serde_json::json!({
            "acquired": false,
            "lock_held": true,
            "holder": lock_holder,
            "rerun_passes": state.get("rerun_passes").cloned().unwrap_or(serde_json::json!([])),
        }));
    }

    let now = Utc::now().to_rfc3339();
    let new_state = enrichment_state_record(
        "running",
        state
            .get("watermark")
            .cloned()
            .unwrap_or(serde_json::Value::Null),
        Some(holder_id),
        Some(now.clone()),
        Vec::new(),
        state
            .get("telemetry")
            .cloned()
            .unwrap_or(serde_json::json!({})),
    );
    if let Some(obj) = payload.metadata.as_object_mut() {
        obj.insert("enrichment_state".to_string(), new_state);
    }
    store
        .upsert(namespace, &registry_id, vector, payload)
        .await
        .map_err(|e| e.to_string())?;
    Ok(serde_json::json!({ "acquired": true }))
}

/// Commit an enrichment run: set state=done, watermark, telemetry; clear lock.
pub async fn enrichment_commit(
    store: &Arc<dyn VectorStore>,
    emb: Option<&Arc<dyn Embedder>>,
    namespace: &str,
    watermark: Value,
    telemetry: Value,
) -> Result<(), String> {
    let _guard = ENRICHMENT_MUTEX.lock().await;
    // Lock order: enrichment first, then the row lock; never the reverse.
    let _row_guard = REGISTRY_ROW_LOCK.lock().await;
    let (registry_id, vector, mut payload) =
        match find_stored_registry_row(store.as_ref(), namespace).await {
            Ok(Some(found)) => found,
            Ok(None) => {
                let Some(emb) = emb else {
                    return Err("registry row missing and no embedder provided".to_string());
                };
                let content = registry_content(namespace);
                let vector = emb.embed(&content).await.map_err(|e| e.to_string())?;
                (
                    registry_row_id(namespace),
                    vector,
                    MemoryPayload {
                        content,
                        user_id: "system".to_string(),
                        memory_type: "fact".to_string(),
                        agent_name: None,
                        location: String::new(),
                        location_lines: String::new(),
                        metadata: registry_metadata(&[]),
                    },
                )
            }
            Err(e) => return Err(e.to_string()),
        };
    let telemetry = normalize_telemetry(telemetry);
    let watermark = normalize_watermark(watermark);
    let state = enrichment_state_record("done", watermark, None, None, Vec::new(), telemetry);
    if let Some(obj) = payload.metadata.as_object_mut() {
        obj.insert("enrichment_state".to_string(), state);
    }
    store
        .upsert(namespace, &registry_id, vector, payload)
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Fail an enrichment run: set state=failed, record stage error in telemetry, clear lock.
pub async fn enrichment_fail(
    store: &Arc<dyn VectorStore>,
    emb: Option<&Arc<dyn Embedder>>,
    namespace: &str,
    stage: &str,
    error: &str,
) -> Result<(), String> {
    enrichment_fail_owned(store, emb, namespace, stage, error, None).await
}

/// Fail an enrichment only while the holder still owns the registry run. A
/// publication loser reporting afterwards must not overwrite a different
/// source's successful commit on the namespace-wide registry row.
pub async fn enrichment_fail_owned(
    store: &Arc<dyn VectorStore>,
    emb: Option<&Arc<dyn Embedder>>,
    namespace: &str,
    stage: &str,
    error: &str,
    holder: Option<&str>,
) -> Result<(), String> {
    let _guard = ENRICHMENT_MUTEX.lock().await;
    // Lock order: enrichment first, then the row lock; never the reverse.
    let _row_guard = REGISTRY_ROW_LOCK.lock().await;
    let (registry_id, vector, mut payload) =
        match find_stored_registry_row(store.as_ref(), namespace).await {
            Ok(Some(found)) => found,
            Ok(None) => {
                let Some(emb) = emb else {
                    return Err("registry row missing and no embedder provided".to_string());
                };
                let content = registry_content(namespace);
                let vector = emb.embed(&content).await.map_err(|e| e.to_string())?;
                (
                    registry_row_id(namespace),
                    vector,
                    MemoryPayload {
                        content,
                        user_id: "system".to_string(),
                        memory_type: "fact".to_string(),
                        agent_name: None,
                        location: String::new(),
                        location_lines: String::new(),
                        metadata: registry_metadata(&[]),
                    },
                )
            }
            Err(e) => return Err(e.to_string()),
        };
    let mut state = enrichment_state(&payload.metadata);
    if let Some(holder) = holder {
        if state.get("lock_holder").and_then(|v| v.as_str()) != Some(holder) {
            return Ok(());
        }
    }
    let mut telemetry = state
        .get("telemetry")
        .cloned()
        .unwrap_or(serde_json::json!({}));
    let mut stages = telemetry
        .get("stages")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    // find or create stage entry
    let mut found = false;
    for st in stages.iter_mut() {
        if st.get("name").and_then(|v| v.as_str()) == Some(stage) {
            let failures = st.get("failures").and_then(|v| v.as_u64()).unwrap_or(0);
            st.as_object_mut()
                .unwrap()
                .insert("failures".to_string(), serde_json::json!(failures + 1));
            st.as_object_mut()
                .unwrap()
                .insert("last_error".to_string(), serde_json::json!(error));
            found = true;
        }
    }
    if !found {
        stages.push(serde_json::json!({
            "name": stage,
            "count": 0,
            "failures": 1,
            "latency_ms": 0,
            "fingerprint": "",
            "last_error": error,
        }));
    }
    telemetry = serde_json::json!({"stages": stages});
    let watermark = state
        .get("watermark")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    let telemetry = normalize_telemetry(telemetry);
    state = enrichment_state_record(
        "failed",
        normalize_watermark(watermark),
        None,
        None,
        Vec::new(),
        telemetry,
    );
    if let Some(obj) = payload.metadata.as_object_mut() {
        obj.insert("enrichment_state".to_string(), state);
    }
    store
        .upsert(namespace, &registry_id, vector, payload)
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}
pub fn enrichment_state(metadata: &Value) -> Value {
    let base = metadata
        .get("enrichment_state")
        .cloned()
        .unwrap_or(serde_json::json!({}));
    normalize_enrichment_state(base)
}

fn normalize_enrichment_state(mut state: Value) -> Value {
    if !state.is_object() {
        state = serde_json::json!({});
    }
    let obj = state.as_object_mut().unwrap();
    if !obj.contains_key("state") {
        obj.insert("state".to_string(), serde_json::json!("pending"));
    }
    if !obj.contains_key("watermark") {
        obj.insert("watermark".to_string(), serde_json::json!(null));
    }
    obj.insert(
        "watermark".to_string(),
        normalize_watermark(
            obj.get("watermark")
                .cloned()
                .unwrap_or(serde_json::Value::Null),
        ),
    );
    if !obj.contains_key("lock_holder") {
        obj.insert("lock_holder".to_string(), serde_json::Value::Null);
    }
    if !obj.contains_key("lock_acquired_at") {
        obj.insert("lock_acquired_at".to_string(), serde_json::Value::Null);
    }
    if !obj.contains_key("rerun_passes") {
        obj.insert("rerun_passes".to_string(), serde_json::json!([]));
    }
    if !obj.contains_key("telemetry") {
        obj.insert(
            "telemetry".to_string(),
            serde_json::json!({"stages":[],"totals":{"count":0,"failures":0,"latency_ms":0}}),
        );
    }
    obj.insert(
        "telemetry".to_string(),
        normalize_telemetry(
            obj.get("telemetry")
                .cloned()
                .unwrap_or(serde_json::json!({})),
        ),
    );
    state
}

pub fn normalize_watermark(w: Value) -> Value {
    match w {
        Value::Object(_) => w,
        Value::Number(n) => serde_json::json!({
            "last_enriched_at": serde_json::Value::Null,
            "enriched_count": n,
            "extractor_fingerprint": "",
            "source_digest": serde_json::Value::Null,
        }),
        Value::Null => serde_json::json!({
            "last_enriched_at": serde_json::Value::Null,
            "enriched_count": 0,
            "extractor_fingerprint": "",
            "source_digest": serde_json::Value::Null,
        }),
        _ => serde_json::json!({
            "last_enriched_at": serde_json::Value::Null,
            "enriched_count": 0,
            "extractor_fingerprint": "",
            "source_digest": serde_json::Value::Null,
        }),
    }
}

pub fn normalize_telemetry(t: Value) -> Value {
    let mut stages: Vec<Value> = t
        .get("stages")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    stages.sort_by(|a, b| {
        let an = a.get("name").and_then(|v| v.as_str()).unwrap_or("");
        let bn = b.get("name").and_then(|v| v.as_str()).unwrap_or("");
        an.cmp(bn)
    });
    let mut total_count = 0u64;
    let mut total_failures = 0u64;
    let mut total_latency = 0u64;
    for st in &stages {
        total_count += st.get("count").and_then(|v| v.as_u64()).unwrap_or(0);
        total_failures += st.get("failures").and_then(|v| v.as_u64()).unwrap_or(0);
        total_latency += st.get("latency_ms").and_then(|v| v.as_u64()).unwrap_or(0);
    }
    serde_json::json!({
        "stages": stages,
        "totals": {
            "count": total_count,
            "failures": total_failures,
            "latency_ms": total_latency,
        }
    })
}

/// Build an enrichment state record.
pub fn enrichment_state_record(
    state: &str,
    watermark: Value,
    lock_holder: Option<&str>,
    lock_acquired_at: Option<String>,
    rerun_passes: Vec<String>,
    telemetry: Value,
) -> Value {
    serde_json::json!({
        "state": state,
        "watermark": normalize_watermark(watermark),
        "lock_holder": lock_holder,
        "lock_acquired_at": lock_acquired_at,
        "rerun_passes": rerun_passes,
        "telemetry": normalize_telemetry(telemetry),
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn registry_error_classification_survives_wrappers() {
        let base = anyhow::Error::new(AmbiguousRegistryRows {
            namespace: "ns".to_string(),
            ids: vec!["a".to_string(), "b".to_string()],
        });
        let wrapped = base.context("outer").context("inner");
        assert!(is_ambiguous_registry_error(&wrapped));
        assert_eq!(registry_error_code(&wrapped), "AMBIGUOUS_REGISTRY_ROWS");
        let msg = registry_error_message("ns", &wrapped);
        assert!(msg.contains("AMBIGUOUS_REGISTRY_ROWS"));
        assert!(!msg.contains("outer"));
        assert!(!msg.contains("a, b"));

        let other = anyhow::anyhow!("db exploded SECRET_RAW_DETAIL");
        let wrapped_other = other.context("wrapper");
        assert!(!is_ambiguous_registry_error(&wrapped_other));
        assert_eq!(registry_error_code(&wrapped_other), "STORE_ERROR");
        let msg2 = registry_error_message("ns", &wrapped_other);
        assert_eq!(
            msg2,
            "STORE_ERROR: registry row unreadable for namespace 'ns'"
        );
        assert!(!msg2.contains("SECRET_RAW_DETAIL"));
        assert!(!msg2.contains("db exploded"));

        let sanitized = sanitize_registry_error("ns", anyhow::anyhow!("SECRET").context("x"));
        assert_eq!(
            sanitized.to_string(),
            "STORE_ERROR: registry row unreadable for namespace 'ns'"
        );
    }

    fn write_marker(dir: &std::path::Path, ns: &str) {
        std::fs::create_dir_all(dir.join(".NeuroStrata")).unwrap();
        std::fs::write(
            dir.join(".NeuroStrata").join("config.json"),
            format!(r#"{{"version":1,"namespace":"{ns}"}}"#),
        )
        .unwrap();
    }

    #[tokio::test]
    async fn marked_namespace_cache_ignores_a_caller_root() {
        use crate::guard::testkit::{MockStore, StubEmbedder};
        let tmp = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(tmp.path()).unwrap();
        let repo = base.join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(repo.join("sub")).unwrap();
        write_marker(&repo, "example-project");
        let store: Arc<dyn VectorStore> = Arc::new(MockStore::new());
        let emb: Arc<dyn Embedder> = Arc::new(StubEmbedder);
        let root = repo.to_string_lossy().into_owned();
        cache_project_root(&store, Some(&emb), "example-project", &root).await;

        let sub = repo.join("sub").to_string_lossy().into_owned();
        // The marker names the namespace in any case spelling.
        for ns in ["example-project", "Example-Project"] {
            cache_project_root_unless_marked(&store, Some(&emb), ns, &sub).await;
            assert_eq!(
                cached_project_root(&store, "example-project")
                    .await
                    .unwrap(),
                Some(root.clone())
            );
        }

        // A broken marker is no reason to overwrite either.
        write_marker(&repo.join("sub"), "x");
        std::fs::write(
            repo.join("sub").join(".NeuroStrata").join("config.json"),
            b"{ no",
        )
        .unwrap();
        cache_project_root_unless_marked(&store, Some(&emb), "example-project", &sub).await;
        assert_eq!(
            cached_project_root(&store, "example-project")
                .await
                .unwrap(),
            Some(root.clone())
        );

        // A caller folder outside the marked checkout (no marker of its own)
        // does not move the cached root either.
        let elsewhere = base.join("scratch");
        std::fs::create_dir_all(&elsewhere).unwrap();
        let elsewhere = elsewhere.to_string_lossy().into_owned();
        cache_project_root_unless_marked(&store, Some(&emb), "example-project", &elsewhere).await;
        assert_eq!(
            cached_project_root(&store, "example-project")
                .await
                .unwrap(),
            Some(root)
        );
    }

    /// The cached checkout's marker is unreadable: an unmarked second clone
    /// must not relocate the pinned root, just as a caller's own unreadable
    /// marker is a warning-and-no-op.
    #[tokio::test]
    async fn unmarked_caller_keeps_a_cached_root_with_an_unreadable_marker() {
        use crate::guard::testkit::{MockStore, StubEmbedder};
        let tmp = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(tmp.path()).unwrap();
        let pinned = base.join("pinned");
        let caller = base.join("caller");
        for dir in [&pinned, &caller] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::create_dir_all(pinned.join(".git")).unwrap();
        write_marker(&pinned, "example-project");
        std::fs::write(pinned.join(".NeuroStrata").join("config.json"), b"{ no").unwrap();
        let store: Arc<dyn VectorStore> = Arc::new(MockStore::new());
        let emb: Arc<dyn Embedder> = Arc::new(StubEmbedder);
        cache_project_root(
            &store,
            Some(&emb),
            "example-project",
            &pinned.to_string_lossy(),
        )
        .await;
        cache_project_root_unless_marked(
            &store,
            Some(&emb),
            "example-project",
            &caller.to_string_lossy(),
        )
        .await;
        assert_eq!(
            cached_project_root(&store, "example-project")
                .await
                .unwrap(),
            Some(pinned.to_string_lossy().into_owned())
        );
    }

    /// A caller that started before a marker writer pinned the root sees the
    /// pin: its checks run under the row lock, not before it.
    #[tokio::test]
    async fn unmarked_caller_waiting_on_the_lock_keeps_a_root_pinned_meanwhile() {
        use crate::guard::testkit::{MockStore, StubEmbedder};
        let tmp = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(tmp.path()).unwrap();
        let old = base.join("old");
        let pinned = base.join("pinned");
        let caller = base.join("caller");
        for dir in [&old, &pinned, &caller] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let store: Arc<dyn VectorStore> = Arc::new(MockStore::new());
        let emb: Arc<dyn Embedder> = Arc::new(StubEmbedder);
        cache_project_root(
            &store,
            Some(&emb),
            "example-project",
            &old.to_string_lossy(),
        )
        .await;

        let held = REGISTRY_ROW_LOCK.lock().await;
        let task = {
            let (store, emb) = (store.clone(), emb.clone());
            let caller = caller.to_string_lossy().into_owned();
            tokio::spawn(async move {
                cache_project_root_unless_marked(&store, Some(&emb), "example-project", &caller)
                    .await
            })
        };
        // Let the caller run up to the lock.
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        // A marker writer pins the root while the caller waits.
        write_marker(&pinned, "example-project");
        assert!(
            cache_project_root_locked(
                &store,
                Some(&emb),
                "example-project",
                &pinned.to_string_lossy()
            )
            .await
        );
        drop(held);
        task.await.unwrap();
        assert_eq!(
            cached_project_root(&store, "example-project")
                .await
                .unwrap(),
            Some(pinned.to_string_lossy().into_owned())
        );
    }

    #[tokio::test]
    async fn unmarked_namespace_cache_still_follows_callers() {
        use crate::guard::testkit::{MockStore, StubEmbedder};
        let tmp = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(tmp.path()).unwrap();
        let repo = base.join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        // A marker that names another namespace does not pin this one.
        write_marker(&repo, "other-project");
        let store: Arc<dyn VectorStore> = Arc::new(MockStore::new());
        let emb: Arc<dyn Embedder> = Arc::new(StubEmbedder);
        let first = repo.to_string_lossy().into_owned();
        cache_project_root_unless_marked(&store, Some(&emb), "example-project", &first).await;
        assert_eq!(
            cached_project_root(&store, "example-project")
                .await
                .unwrap(),
            Some(first)
        );
        let plain = base.join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        let second = plain.to_string_lossy().into_owned();
        cache_project_root_unless_marked(&store, Some(&emb), "example-project", &second).await;
        assert_eq!(
            cached_project_root(&store, "example-project")
                .await
                .unwrap(),
            Some(second)
        );
    }

    #[tokio::test]
    async fn set_project_root_stores_the_given_root() {
        use crate::guard::testkit::{MockStore, StubEmbedder};
        let tmp = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(tmp.path()).unwrap();
        let store: Arc<dyn VectorStore> = Arc::new(MockStore::new());
        let emb: Arc<dyn Embedder> = Arc::new(StubEmbedder);
        set_project_root(&store, Some(&emb), "example-project", &base).await;
        assert_eq!(
            cached_project_root(&store, "example-project")
                .await
                .unwrap(),
            Some(base.to_string_lossy().into_owned())
        );
    }

    /// A store whose `get` yields after reading, so two read-modify-write
    /// sequences on one row interleave unless something serializes them.
    struct YieldStore {
        inner: crate::guard::testkit::MockStore,
    }
    impl crate::traits::AsAny for YieldStore {
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }
    #[async_trait::async_trait]
    impl VectorStore for YieldStore {
        async fn init(&self, ns: &str) -> anyhow::Result<()> {
            self.inner.init(ns).await
        }
        async fn active_generation_snapshot(
            &self,
            ns: &str,
        ) -> anyhow::Result<Vec<(String, u64, u64)>> {
            self.inner.active_generation_snapshot(ns).await
        }
        async fn upsert(
            &self,
            ns: &str,
            id: &str,
            v: Vec<f32>,
            p: MemoryPayload,
        ) -> anyhow::Result<crate::traits::UpsertReport> {
            self.inner.upsert(ns, id, v, p).await
        }
        async fn search(
            &self,
            ns: &str,
            v: Vec<f32>,
            l: usize,
            it: bool,
            ia: bool,
        ) -> anyhow::Result<Vec<crate::traits::SearchResult>> {
            self.inner.search(ns, v, l, it, ia).await
        }
        async fn delete(&self, ns: &str, id: &str) -> anyhow::Result<()> {
            self.inner.delete(ns, id).await
        }
        async fn clear_ingested(&self, ns: &str) -> anyhow::Result<()> {
            self.inner.clear_ingested(ns).await
        }
        async fn relink_edges(&self, ns: &str, sk: &str) -> anyhow::Result<usize> {
            self.inner.relink_edges(ns, sk).await
        }
        async fn list(
            &self,
            ns: &str,
            u: Option<&str>,
            mt: Option<&str>,
        ) -> anyhow::Result<Vec<crate::traits::SearchResult>> {
            self.inner.list(ns, u, mt).await
        }
        async fn list_marked_registry_rows(
            &self,
            namespace: &str,
            limit: usize,
        ) -> anyhow::Result<Vec<crate::traits::SearchResult>> {
            self.inner.list_marked_registry_rows(namespace, limit).await
        }
        async fn get(
            &self,
            ns: &str,
            id: &str,
        ) -> anyhow::Result<Option<(Vec<f32>, MemoryPayload)>> {
            let found = self.inner.get(ns, id).await;
            tokio::task::yield_now().await;
            found
        }
        async fn relocate(
            &self,
            id: &str,
            from: &str,
            to: &str,
        ) -> anyhow::Result<crate::traits::RelocateOutcome> {
            self.inner.relocate(id, from, to).await
        }
        async fn list_namespaces(&self) -> anyhow::Result<Vec<String>> {
            self.inner.list_namespaces().await
        }
        async fn export_graph(
            &self,
            ir: bool,
            ia: bool,
            pc: &std::collections::HashMap<String, std::path::PathBuf>,
            ao: Option<&crate::source_context::ScopedAnchorOverride>,
        ) -> anyhow::Result<serde_json::Value> {
            self.inner.export_graph(ir, ia, pc, ao).await
        }
        async fn increment_access_count(&self, ns: &str, id: &str) -> anyhow::Result<()> {
            self.inner.increment_access_count(ns, id).await
        }
        async fn export_database(&self, dir: &str) -> anyhow::Result<()> {
            self.inner.export_database(dir).await
        }
        async fn checkpoint(&self) -> anyhow::Result<()> {
            self.inner.checkpoint().await
        }
    }

    pub(crate) fn yield_store() -> Arc<dyn VectorStore> {
        Arc::new(YieldStore {
            inner: crate::guard::testkit::MockStore::new(),
        })
    }

    #[tokio::test]
    async fn cache_write_and_domain_registry_write_both_survive() {
        use crate::guard::testkit::StubEmbedder;
        let emb: Arc<dyn Embedder> = Arc::new(StubEmbedder);
        for i in 0..50 {
            let store = yield_store();
            let root = format!("/example/root-{i}");
            let domains = vec!["auth".to_string()];
            let (_, warning) = tokio::join!(
                cache_project_root(&store, Some(&emb), "example-project", &root),
                write_registry(&store, &emb, "example-project", &domains),
            );
            assert_eq!(warning, None, "round {i}");
            assert_eq!(
                cached_project_root(&store, "example-project")
                    .await
                    .unwrap(),
                Some(root),
                "round {i}: the cached root"
            );
            assert_eq!(
                read_domains(&store, "example-project").await.unwrap(),
                domains,
                "round {i}: the domain registry"
            );
        }
    }

    #[tokio::test]
    async fn write_registry_refuses_an_invalid_registry_shacl_document() {
        use crate::guard::testkit::{MockStore, StubEmbedder};
        let store: Arc<dyn VectorStore> = Arc::new(MockStore::new());
        let emb: Arc<dyn Embedder> = Arc::new(StubEmbedder);
        let namespace = "example-project";
        let registry_id = registry_row_id(namespace);
        let mut metadata = registry_metadata(&["auth".to_string()]);
        metadata.as_object_mut().unwrap().insert(
            "shacl_shapes".to_string(),
            serde_json::json!("not turtle @@@"),
        );
        store
            .upsert(
                namespace,
                &registry_id,
                vec![0.0; 4],
                MemoryPayload {
                    content: registry_content(namespace),
                    user_id: "system".to_string(),
                    memory_type: "fact".to_string(),
                    agent_name: None,
                    location: String::new(),
                    location_lines: String::new(),
                    metadata,
                },
            )
            .await
            .unwrap();

        let warning = write_registry(&store, &emb, namespace, &["beta".to_string()])
            .await
            .expect("an invalid SHACL document must be reported, not written");
        assert!(warning.contains("INVALID_ONTOLOGY_SYNTAX"), "{warning}");
        let (_, payload) = store.get(namespace, &registry_id).await.unwrap().unwrap();
        assert_eq!(
            registry_domains(&payload.metadata),
            vec!["auth".to_string()],
            "the refused write must not mutate the registry row"
        );
    }

    #[tokio::test]
    async fn doctor_state_write_keeps_concurrent_project_root() {
        use crate::guard::testkit::StubEmbedder;
        let emb: Arc<dyn Embedder> = Arc::new(StubEmbedder);
        for i in 0..20 {
            let store = yield_store();
            cache_project_root(&store, Some(&emb), "example-project", "/example/old").await;
            let root = std::path::PathBuf::from(format!("/example/new-{i}"));
            let state = serde_json::json!({ "session_counter": i });
            tokio::join!(
                write_doctor_state(&store, "example-project", state),
                set_project_root(&store, Some(&emb), "example-project", &root),
            );
            assert_eq!(
                cached_project_root(&store, "example-project")
                    .await
                    .unwrap(),
                Some(root.to_string_lossy().into_owned()),
                "round {i}: the root"
            );
            let (_, payload) = store
                .get("example-project", &registry_row_id("example-project"))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                payload.metadata["doctor_state"]["session_counter"],
                serde_json::json!(i),
                "round {i}: the doctor state"
            );
        }
    }

    #[tokio::test]
    async fn set_project_root_maps_linked_worktree_to_main_checkout() {
        use crate::guard::testkit::{MockStore, StubEmbedder};
        let tmp = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(tmp.path()).unwrap();
        let main = base.join("main");
        let linked = base.join("linked");
        std::fs::create_dir_all(&main).unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .args(args)
                .current_dir(&main)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        git(&["init", "-b", "main"]);
        git(&["commit", "--allow-empty", "-m", "init"]);
        git(&[
            "worktree",
            "add",
            "-b",
            "feature/linked",
            linked.to_str().unwrap(),
        ]);
        std::fs::create_dir_all(linked.join("pkg")).unwrap();
        // A main checkout holding only `.git` is not taken as one (it may be
        // a separate git dir); a real checkout holds files.
        std::fs::create_dir_all(main.join("pkg")).unwrap();

        let store: Arc<dyn VectorStore> = Arc::new(MockStore::new());
        let emb: Arc<dyn Embedder> = Arc::new(StubEmbedder);
        set_project_root(&store, Some(&emb), "example-project", &linked.join("pkg")).await;
        assert_eq!(
            cached_project_root(&store, "example-project")
                .await
                .unwrap(),
            Some(main.join("pkg").to_string_lossy().into_owned())
        );
    }

    #[test]
    fn a_registry_row_id_is_stable_and_namespaced() {
        let id = registry_row_id("NeuroStrata");
        assert_eq!(id, registry_row_id("NeuroStrata"), "stable for a namespace");
        assert_ne!(id, registry_row_id("Other"), "distinct per namespace");
        let parsed = uuid::Uuid::parse_str(&id).expect("the mesh skips a non-UUID id");
        assert_eq!(parsed.get_version_num(), 5);
    }

    #[test]
    fn registry_domains_sorts_and_deduplicates_and_registry_metadata_round_trips() {
        let metadata = serde_json::json!({
            "domain_registry": { "domains": ["database-access", "auth", "auth"] }
        });

        let domains = registry_domains(&metadata);
        assert_eq!(domains, vec!["auth", "database-access"]);

        let round_tripped = registry_metadata(&domains);
        assert_eq!(registry_domains(&round_tripped), domains);
        assert_eq!(round_tripped["eligibility"], serde_json::json!("private"));
    }

    #[test]
    fn registry_domains_of_an_absent_or_malformed_shape_is_empty() {
        assert!(registry_domains(&serde_json::json!({})).is_empty());
        assert!(registry_domains(&serde_json::json!({ "domain_registry": "x" })).is_empty());
    }

    #[test]
    fn only_a_row_carrying_domain_registry_is_the_registry_row() {
        assert!(is_registry_row(&serde_json::json!({
            "domain_registry": { "domains": [] }
        })));
        assert!(!is_registry_row(&serde_json::json!({ "domain": "auth" })));
        assert!(!is_registry_row(&serde_json::json!({})));
    }

    #[tokio::test]
    async fn cached_project_root_treats_missing_or_invalid_metadata_as_none() {
        use crate::guard::testkit::MockStore;
        use crate::traits::VectorStore;
        use std::sync::Arc;

        let store: Arc<dyn VectorStore> = Arc::new(MockStore::new());

        // No registry row at all -> Ok(None).
        assert_eq!(
            cached_project_root(&store, "ns")
                .await
                .expect("missing row ok"),
            None
        );

        // A registry row whose `project_root` is blank -> Ok(None).
        store
            .upsert(
                "ns",
                &registry_row_id("ns"),
                vec![0.0; 4],
                MemoryPayload {
                    content: "registry".to_string(),
                    user_id: "system".to_string(),
                    memory_type: "fact".to_string(),
                    agent_name: None,
                    location: String::new(),
                    location_lines: String::new(),
                    metadata: serde_json::json!({
                        "domain_registry": { "domains": [] },
                        "project_root": "   ",
                    }),
                },
            )
            .await
            .expect("upsert registry row");
        assert_eq!(
            cached_project_root(&store, "ns")
                .await
                .expect("blank root ok"),
            None
        );

        // A valid, non-blank root is trimmed and returned.
        store
            .upsert(
                "ns",
                &registry_row_id("ns"),
                vec![0.0; 4],
                MemoryPayload {
                    content: "registry".to_string(),
                    user_id: "system".to_string(),
                    memory_type: "fact".to_string(),
                    agent_name: None,
                    location: String::new(),
                    location_lines: String::new(),
                    metadata: serde_json::json!({
                        "domain_registry": { "domains": [] },
                        "project_root": "  /work/project  ",
                    }),
                },
            )
            .await
            .expect("upsert registry row with root");
        assert_eq!(
            cached_project_root(&store, "ns")
                .await
                .expect("valid root ok"),
            Some("/work/project".to_string())
        );
    }

    /// A store where the registry row a write landed on vanishes before the
    /// retry, and the first write drops one wanted domain (another writer's
    /// merge): the retry must re-read as a first write and go back to the
    /// canonical id (#746 F0507).
    struct VanishingStore {
        inner: crate::guard::testkit::MockStore,
        relocated_id: String,
        relocated_gets: std::sync::atomic::AtomicUsize,
        upserts: std::sync::atomic::AtomicUsize,
    }
    impl crate::traits::AsAny for VanishingStore {
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }
    #[async_trait::async_trait]
    impl VectorStore for VanishingStore {
        async fn init(&self, ns: &str) -> anyhow::Result<()> {
            self.inner.init(ns).await
        }
        async fn active_generation_snapshot(
            &self,
            ns: &str,
        ) -> anyhow::Result<Vec<(String, u64, u64)>> {
            self.inner.active_generation_snapshot(ns).await
        }
        async fn upsert(
            &self,
            ns: &str,
            id: &str,
            v: Vec<f32>,
            mut p: MemoryPayload,
        ) -> anyhow::Result<crate::traits::UpsertReport> {
            // The seed is upsert 0; the write under test is upsert 1.
            if self
                .upserts
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                == 1
            {
                // Another writer merged a row without the last wanted slug.
                if let Some(domains) = p
                    .metadata
                    .get_mut("domain_registry")
                    .and_then(|r| r.get_mut("domains"))
                    .and_then(Value::as_array_mut)
                {
                    domains.pop();
                }
            }
            self.inner.upsert(ns, id, v, p).await
        }
        async fn search(
            &self,
            ns: &str,
            v: Vec<f32>,
            l: usize,
            it: bool,
            ia: bool,
        ) -> anyhow::Result<Vec<crate::traits::SearchResult>> {
            self.inner.search(ns, v, l, it, ia).await
        }
        async fn delete(&self, ns: &str, id: &str) -> anyhow::Result<()> {
            self.inner.delete(ns, id).await
        }
        async fn clear_ingested(&self, ns: &str) -> anyhow::Result<()> {
            self.inner.clear_ingested(ns).await
        }
        async fn relink_edges(&self, ns: &str, sk: &str) -> anyhow::Result<usize> {
            self.inner.relink_edges(ns, sk).await
        }
        async fn list(
            &self,
            ns: &str,
            u: Option<&str>,
            mt: Option<&str>,
        ) -> anyhow::Result<Vec<crate::traits::SearchResult>> {
            self.inner.list(ns, u, mt).await
        }
        async fn list_marked_registry_rows(
            &self,
            namespace: &str,
            limit: usize,
        ) -> anyhow::Result<Vec<crate::traits::SearchResult>> {
            self.inner.list_marked_registry_rows(namespace, limit).await
        }
        async fn get(
            &self,
            ns: &str,
            id: &str,
        ) -> anyhow::Result<Option<(Vec<f32>, MemoryPayload)>> {
            if id == self.relocated_id {
                // The initial find, the post-write re-read, then the retry's
                // re-read: the third is the one where a concurrent writer has
                // deleted the row.
                let seen = self
                    .relocated_gets
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if seen == 2 {
                    return Ok(None);
                }
            }
            self.inner.get(ns, id).await
        }
        async fn relocate(
            &self,
            id: &str,
            from: &str,
            to: &str,
        ) -> anyhow::Result<crate::traits::RelocateOutcome> {
            self.inner.relocate(id, from, to).await
        }
        async fn list_namespaces(&self) -> anyhow::Result<Vec<String>> {
            self.inner.list_namespaces().await
        }
        async fn export_graph(
            &self,
            ir: bool,
            ia: bool,
            pc: &std::collections::HashMap<String, std::path::PathBuf>,
            ao: Option<&crate::source_context::ScopedAnchorOverride>,
        ) -> anyhow::Result<serde_json::Value> {
            self.inner.export_graph(ir, ia, pc, ao).await
        }
        async fn increment_access_count(&self, ns: &str, id: &str) -> anyhow::Result<()> {
            self.inner.increment_access_count(ns, id).await
        }
        async fn export_database(&self, dir: &str) -> anyhow::Result<()> {
            self.inner.export_database(dir).await
        }
        async fn checkpoint(&self) -> anyhow::Result<()> {
            self.inner.checkpoint().await
        }
    }

    #[tokio::test]
    async fn a_vanished_registry_row_sends_the_retry_back_to_the_canonical_id() {
        use crate::guard::testkit::StubEmbedder;
        let namespace = "example-project";
        let canonical_id = registry_row_id(namespace);
        let relocated_id = registry_row_id("elsewhere");
        let store = Arc::new(VanishingStore {
            inner: crate::guard::testkit::MockStore::new(),
            relocated_id: relocated_id.clone(),
            relocated_gets: std::sync::atomic::AtomicUsize::new(0),
            upserts: std::sync::atomic::AtomicUsize::new(0),
        });
        store
            .upsert(
                namespace,
                &relocated_id,
                vec![0.0; 4],
                MemoryPayload {
                    content: registry_content(namespace),
                    user_id: "system".to_string(),
                    memory_type: "fact".to_string(),
                    agent_name: None,
                    location: String::new(),
                    location_lines: String::new(),
                    metadata: registry_metadata(&["auth".to_string()]),
                },
            )
            .await
            .expect("seed relocated registry row");
        let store: Arc<dyn VectorStore> = store;
        let emb: Arc<dyn Embedder> = Arc::new(StubEmbedder);
        assert_eq!(
            write_registry(&store, &emb, namespace, &["beta".to_string()]).await,
            None
        );
        let (_, canonical) = store
            .get(namespace, &canonical_id)
            .await
            .expect("read canonical id")
            .expect("the retry writes the canonical row");
        assert_eq!(
            registry_domains(&canonical.metadata),
            vec!["auth".to_string(), "beta".to_string()]
        );
    }

    #[tokio::test]
    async fn registry_caches_follow_a_relocated_registry_row() {
        use crate::guard::testkit::{MockStore, StubEmbedder};
        use crate::traits::VectorStore;
        use serde_json::json;
        use std::sync::Arc;

        let store: Arc<dyn VectorStore> = Arc::new(MockStore::new());
        let emb: Arc<dyn Embedder> = Arc::new(StubEmbedder);
        let namespace = "example-project";
        let canonical_id = registry_row_id(namespace);
        let relocated_id = registry_row_id("elsewhere");
        let mut metadata = registry_metadata(&["auth".to_string()]);
        metadata["project_root"] = serde_json::json!("/work/old");
        store
            .upsert(
                namespace,
                &relocated_id,
                vec![0.0; 4],
                MemoryPayload {
                    content: registry_content(namespace),
                    user_id: "system".to_string(),
                    memory_type: "fact".to_string(),
                    agent_name: None,
                    location: String::new(),
                    location_lines: String::new(),
                    metadata,
                },
            )
            .await
            .expect("seed relocated registry row");

        assert_eq!(
            cached_project_root(&store, namespace)
                .await
                .expect("cached root"),
            Some("/work/old".to_string())
        );
        assert_eq!(registry_domain_count(&store, namespace).await, 1);
        assert_eq!(
            read_domains(&store, namespace).await.expect("read domains"),
            vec!["auth".to_string()]
        );
        assert!(
            cache_project_root(&store, Some(&emb), namespace, "/work/new").await,
            "cache_project_root updates the relocated row"
        );
        write_doctor_state(&store, namespace, serde_json::json!({"session_counter": 1})).await;
        let (_, relocated) = store
            .get(namespace, &relocated_id)
            .await
            .expect("read relocated row")
            .expect("relocated row present");
        assert_eq!(relocated.metadata["project_root"], json!("/work/new"));
        assert_eq!(
            relocated.metadata["doctor_state"]["session_counter"],
            json!(1)
        );
        assert!(
            store
                .get(namespace, &canonical_id)
                .await
                .expect("read canonical id")
                .is_none(),
            "no duplicate canonical registry row was seeded"
        );

        assert_eq!(
            write_registry(&store, &emb, namespace, &["beta".to_string()]).await,
            None,
            "write_registry merges into the relocated row"
        );
        let (_, relocated) = store
            .get(namespace, &relocated_id)
            .await
            .expect("read relocated row after domain write")
            .expect("relocated row still present");
        assert_eq!(
            registry_domains(&relocated.metadata),
            vec!["auth".to_string(), "beta".to_string()]
        );
        assert!(
            store
                .get(namespace, &canonical_id)
                .await
                .expect("read canonical id after write")
                .is_none(),
            "writing domains does not seed a duplicate canonical row"
        );
    }

    #[test]
    fn canonical_id_alone_is_not_a_registry_row() {
        let row = |content: &str, metadata: Value| MemoryPayload {
            content: content.to_string(),
            user_id: "owner".to_string(),
            memory_type: "fact".to_string(),
            agent_name: None,
            location: String::new(),
            location_lines: String::new(),
            metadata,
        };
        let namespace = "ns";
        let canonical_id = registry_row_id(namespace);
        assert!(is_registry_row_payload(
            &canonical_id,
            namespace,
            &row(&registry_content(namespace), serde_json::json!({}))
        ));
        assert!(!is_registry_row_payload(
            &canonical_id,
            namespace,
            &row("unrelated row", serde_json::json!({}))
        ));
        assert!(is_registry_row_payload(
            "relocated-id",
            namespace,
            &row("relocated", registry_metadata(&[]))
        ));
    }

    #[tokio::test]
    async fn cached_project_root_propagates_store_read_error() {
        use crate::guard::testkit::MockStore;
        use crate::traits::{AsAny, UpsertReport, VectorStore};
        use std::sync::Arc;

        struct ErrStore {
            inner: Arc<MockStore>,
        }
        impl AsAny for ErrStore {
            fn as_any(&self) -> &dyn std::any::Any {
                self
            }
        }
        #[async_trait::async_trait]
        impl VectorStore for ErrStore {
            async fn init(&self, ns: &str) -> anyhow::Result<()> {
                self.inner.init(ns).await
            }
            async fn active_generation_snapshot(
                &self,
                ns: &str,
            ) -> anyhow::Result<Vec<(String, u64, u64)>> {
                self.inner.active_generation_snapshot(ns).await
            }
            async fn upsert(
                &self,
                ns: &str,
                id: &str,
                v: Vec<f32>,
                p: MemoryPayload,
            ) -> anyhow::Result<UpsertReport> {
                self.inner.upsert(ns, id, v, p).await
            }
            async fn search(
                &self,
                ns: &str,
                v: Vec<f32>,
                l: usize,
                it: bool,
                ia: bool,
            ) -> anyhow::Result<Vec<crate::traits::SearchResult>> {
                self.inner.search(ns, v, l, it, ia).await
            }
            async fn delete(&self, ns: &str, id: &str) -> anyhow::Result<()> {
                self.inner.delete(ns, id).await
            }
            async fn clear_ingested(&self, ns: &str) -> anyhow::Result<()> {
                self.inner.clear_ingested(ns).await
            }
            async fn relink_edges(&self, ns: &str, sk: &str) -> anyhow::Result<usize> {
                self.inner.relink_edges(ns, sk).await
            }
            async fn list(
                &self,
                ns: &str,
                u: Option<&str>,
                mt: Option<&str>,
            ) -> anyhow::Result<Vec<crate::traits::SearchResult>> {
                self.inner.list(ns, u, mt).await
            }
            async fn get(
                &self,
                ns: &str,
                id: &str,
            ) -> anyhow::Result<Option<(Vec<f32>, MemoryPayload)>> {
                if id == registry_row_id(ns) {
                    Err(anyhow::anyhow!("boom-read"))
                } else {
                    self.inner.get(ns, id).await
                }
            }
            async fn relocate(
                &self,
                id: &str,
                from: &str,
                to: &str,
            ) -> anyhow::Result<crate::traits::RelocateOutcome> {
                self.inner.relocate(id, from, to).await
            }
            async fn list_namespaces(&self) -> anyhow::Result<Vec<String>> {
                self.inner.list_namespaces().await
            }
            async fn export_graph(
                &self,
                ir: bool,
                ia: bool,
                pc: &std::collections::HashMap<String, std::path::PathBuf>,
                ao: Option<&crate::source_context::ScopedAnchorOverride>,
            ) -> anyhow::Result<serde_json::Value> {
                self.inner.export_graph(ir, ia, pc, ao).await
            }
            async fn increment_access_count(&self, ns: &str, id: &str) -> anyhow::Result<()> {
                self.inner.increment_access_count(ns, id).await
            }
            async fn export_database(&self, dir: &str) -> anyhow::Result<()> {
                self.inner.export_database(dir).await
            }
            async fn checkpoint(&self) -> anyhow::Result<()> {
                self.inner.checkpoint().await
            }
        }

        let store: Arc<dyn VectorStore> = Arc::new(ErrStore {
            inner: Arc::new(MockStore::new()),
        });
        let err = cached_project_root(&store, "ns")
            .await
            .expect_err("store read must fail closed");
        // The raw store detail is classified and stripped, never leaked.
        assert!(err.to_string().contains("STORE_ERROR"));
        assert!(err.to_string().contains("'ns'"));
        assert!(!err.to_string().contains("boom-read"));
    }

    // --- F15 (neurostrata-hs23) Domain DAG and aliases ---
    #[test]
    fn test_f15_domain_dag_parent_aliases_and_cycle_rejection() {
        // Valid parent/child DAG with normalized aliases
        let valid = serde_json::json!([
            {"slug":"parent","parent":null,"aliases":["par","parent-alias"],"concept_iri":null},
            {"slug":"child","parent":"parent","aliases":["kid"],"concept_iri":null}
        ]);
        assert!(validate_domain_entries(valid.as_array().unwrap()).is_ok());

        // Alias dedup: duplicate alias within same entry -> collision
        let dup_alias = serde_json::json!([
            {"slug":"a","parent":null,"aliases":["z","z"],"concept_iri":null}
        ]);
        let err = validate_domain_entries(dup_alias.as_array().unwrap()).unwrap_err();
        assert!(err.contains("collides"), "duplicate alias: {}", err);

        // Parent cycle a -> b -> a
        let cycle = serde_json::json!([
            {"slug":"a","parent":"b","aliases":[],"concept_iri":null},
            {"slug":"b","parent":"a","aliases":[],"concept_iri":null}
        ]);
        let err = validate_domain_entries(cycle.as_array().unwrap()).unwrap_err();
        assert!(err.contains("cycle"), "expected cycle error, got: {}", err);

        // Case-folded alias collision with slug across entries
        let case_collision = serde_json::json!([
            {"slug":"auth","parent":null,"aliases":["AUTH"],"concept_iri":null}
        ]);
        let err = validate_domain_entries(case_collision.as_array().unwrap()).unwrap_err();
        assert!(
            err.contains("collides"),
            "expected alias collision, got: {}",
            err
        );

        // registry_metadata_v2 sorts and preserves v2 shape; write_registry preserves unrelated keys
        let entries = serde_json::json!([
            {"slug":"auth","parent":null,"aliases":["authentication"],"concept_iri":"http://example/auth"}
        ]).as_array().unwrap().to_vec();
        let v2_meta = registry_metadata_v2(&entries);
        assert!(
            v2_meta
                .get("domain_registry")
                .unwrap()
                .get("version")
                .unwrap()
                .as_u64()
                == Some(2)
        );
        let slugs: Vec<String> = v2_meta.get("domain_registry").unwrap()["domains"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.get("slug").unwrap().as_str().unwrap().to_string())
            .collect();
        assert_eq!(slugs, vec!["auth"]);
    }

    // F12 (neurostrata-o2m6) Watermarks
    #[tokio::test]
    async fn test_f12_enrichment_watermark_persistence_and_normalization() {
        use crate::guard::testkit::{MockStore, StubEmbedder};
        use crate::traits::VectorStore;
        use std::sync::Arc;
        let store: Arc<dyn VectorStore> = Arc::new(MockStore::new());
        let emb_trait: Arc<dyn crate::traits::Embedder> = Arc::new(StubEmbedder);
        let _emb = Arc::new(StubEmbedder);
        let namespace = "test-f12";
        // Pre-populate registry row so enrichment_commit needs no emb
        let payload = MemoryPayload {
            content: registry_content(namespace),
            user_id: "system".to_string(),
            memory_type: "fact".to_string(),
            agent_name: None,
            location: String::new(),
            location_lines: String::new(),
            metadata: serde_json::json!({
                "domain_registry": {"version":2,"domains":[{"slug":"x","parent":null,"aliases":[],"concept_iri":null}]},
                "eligibility":"private"
            }),
        };
        let _ = store
            .upsert(
                namespace,
                &registry_row_id(namespace),
                vec![0.0; 4],
                payload,
            )
            .await;

        let wm = serde_json::json!({
            "last_enriched_at":"2026-01-01T00:00:00Z",
            "enriched_count":42,
            "extractor_fingerprint":"fp-1",
            "source_digest":"digest-abc"
        });
        enrichment_commit(
            &store,
            Some(&emb_trait),
            namespace,
            wm.clone(),
            serde_json::json!({"stages":[]}),
        )
        .await
        .unwrap();

        let meta = store
            .get(namespace, &registry_row_id(namespace))
            .await
            .unwrap()
            .unwrap()
            .1
            .metadata;
        let state = enrichment_state(&meta);
        let stored_wm = state.get("watermark").cloned().unwrap();
        assert_eq!(stored_wm["enriched_count"], 42);
        assert_eq!(stored_wm["extractor_fingerprint"], "fp-1");
        assert_eq!(stored_wm["source_digest"], "digest-abc");

        // Normalization: number -> structured object, null -> zeroed
        let norm = normalize_watermark(serde_json::json!(99));
        assert_eq!(norm["enriched_count"], 99);
        assert!(norm["last_enriched_at"].is_null());
        assert_eq!(norm["extractor_fingerprint"], "");

        // Read back via enrichment_state on payload metadata
        assert_eq!(enrichment_state(&meta).get("state").unwrap(), "done");
    }

    // F14 (neurostrata-u6yl / neurostrata-bgik) Enrichment telemetry
    #[test]
    fn test_f14_enrichment_telemetry_shape_and_failure_recording() {
        // normalize_telemetry sorting + totals
        let telemetry = serde_json::json!({
            "stages": [
                {"name":"load","count":4,"failures":1,"latency_ms":200,"fingerprint":"f2","last_error":null},
                {"name":"extract","count":1,"failures":0,"latency_ms":50,"fingerprint":"f1","last_error":null}
            ]
        });
        let norm = normalize_telemetry(telemetry);
        let stages = norm.get("stages").unwrap().as_array().unwrap();
        assert_eq!(stages.len(), 2);
        assert_eq!(stages[0]["name"], "extract");
        assert_eq!(stages[1]["name"], "load");
        let totals = norm.get("totals").unwrap();
        assert_eq!(totals["count"], 5);
        assert_eq!(totals["failures"], 1);
        assert_eq!(totals["latency_ms"], 250);

        // enrichment_fail recording (simulated using direct metadata mutation + state construction)
        let meta = serde_json::json!({
            "enrichment_state": {
                "state":"running",
                "watermark":null,
                "lock_holder":"worker-3",
                "lock_acquired_at":"2026-01-01T00:00:00Z",
                "rerun_passes":[],
                "telemetry":{"stages":[{"name":"ingest","count":2,"failures":0,"latency_ms":30,"fingerprint":"","last_error":null}],"totals":{"count":2,"failures":0,"latency_ms":30}}
            }
        });
        // Verify failure path sets state, increments failures, last_error, clears lock
        let state_before = enrichment_state(&meta);
        assert_eq!(state_before.get("state").unwrap(), "running");
        assert_eq!(state_before.get("lock_holder").unwrap(), "worker-3");
        // Direct construction of failed record (mirrors enrichment_fail)
        let failed_state = enrichment_state_record(
            "failed",
            serde_json::json!(null),
            None,
            None,
            vec![],
            serde_json::json!({
                "stages":[{"name":"ingest","count":2,"failures":1,"latency_ms":30,"fingerprint":"","last_error":"bad file"}]
            }),
        );
        assert_eq!(failed_state["state"], "failed");
        assert!(failed_state.get("lock_holder").unwrap().is_null());
        let t = failed_state.get("telemetry").unwrap();
        let stage = t.get("stages").unwrap().as_array().unwrap()[0].clone();
        assert_eq!(stage["failures"], 1);
        assert_eq!(stage["last_error"], "bad file");
    }

    // F24 (neurostrata-mlle / neurostrata-cjb3) Enrichment locking
    #[tokio::test]
    async fn test_f24_enrichment_lock_acquire_conflict_and_release() {
        use crate::guard::testkit::{MockStore, StubEmbedder};
        use crate::traits::VectorStore;
        use std::sync::Arc;
        let store: Arc<dyn VectorStore> = Arc::new(MockStore::new());
        let emb_trait: Arc<dyn crate::traits::Embedder> = Arc::new(StubEmbedder);
        let _emb = Arc::new(StubEmbedder);
        let namespace = "test-f24";
        let payload = MemoryPayload {
            content: registry_content(namespace),
            user_id: "system".to_string(),
            memory_type: "fact".to_string(),
            agent_name: None,
            location: String::new(),
            location_lines: String::new(),
            metadata: serde_json::json!({
                "domain_registry":{"version":2,"domains":[]},
                "eligibility":"private"
            }),
        };
        let _ = store
            .upsert(
                namespace,
                &registry_row_id(namespace),
                vec![0.0; 4],
                payload,
            )
            .await;

        // Acquire for worker-1
        let res = enrichment_start(&store, Some(&emb_trait), namespace, "worker-1")
            .await
            .unwrap();
        assert_eq!(res["acquired"], true);

        // Conflict while locked
        let res2 = enrichment_start(&store, Some(&emb_trait), namespace, "worker-2")
            .await
            .unwrap();
        assert_eq!(res2["acquired"], false);
        assert_eq!(res2["lock_held"], true);
        assert_eq!(res2["holder"], "worker-1");

        // Commit clears lock; subsequent acquire succeeds
        enrichment_commit(
            &store,
            Some(&emb_trait),
            namespace,
            serde_json::json!({}),
            serde_json::json!({}),
        )
        .await
        .unwrap();
        let res3 = enrichment_start(&store, Some(&emb_trait), namespace, "worker-2")
            .await
            .unwrap();
        assert_eq!(res3["acquired"], true);
    }

    fn reg_payload(ns: &str, meta: serde_json::Value) -> MemoryPayload {
        MemoryPayload {
            content: registry_content(ns),
            user_id: "system".to_string(),
            memory_type: "fact".to_string(),
            agent_name: None,
            location: String::new(),
            location_lines: String::new(),
            metadata: meta,
        }
    }

    fn reg_meta_v1(slugs: &[&str]) -> serde_json::Value {
        registry_metadata(&slugs.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn select_registry_row_active_vs_stored_and_ambiguity() {
        let ns = "ns-reg-sel";
        let cid = registry_row_id(ns);
        let now = 1_800_000_000i64;
        let canonical = reg_payload(ns, reg_meta_v1(&["a"]));
        // Active canonical wins and requires strict shape + active.
        let got = select_registry_row(
            ns,
            &cid,
            vec![
                ("z-marked".to_string(), {
                    let mut p = canonical.clone();
                    p.metadata["domain_registry"] =
                        serde_json::json!({"version":2,"domains":["a"]});
                    p
                }),
                (cid.clone(), canonical.clone()),
            ],
            RegistryLookupMode::Active { now_ts: now },
        )
        .unwrap()
        .unwrap();
        assert_eq!(got.0, cid);

        // Active rejects malformed/inactive canonical and falls back to single marked active row.
        let mut inactive = canonical.clone();
        inactive.metadata["archived"] = serde_json::json!(true);
        let marked = reg_payload(ns, reg_meta_v1(&["b"]));
        let got = select_registry_row(
            ns,
            &cid,
            vec![
                (cid.clone(), inactive.clone()),
                ("m1".to_string(), marked.clone()),
            ],
            RegistryLookupMode::Active { now_ts: now },
        )
        .unwrap()
        .unwrap();
        assert_eq!(got.0, "m1");

        // A qualifying canonical row wins even when two marked rows would
        // otherwise be ambiguous: canonical identity is not a tie to break.
        for mode in [
            RegistryLookupMode::Active { now_ts: now },
            RegistryLookupMode::Stored,
        ] {
            let got = select_registry_row(
                ns,
                &cid,
                vec![
                    ("a-row".to_string(), marked.clone()),
                    (cid.clone(), canonical.clone()),
                    ("z-row".to_string(), marked.clone()),
                ],
                mode,
            )
            .unwrap()
            .unwrap();
            assert_eq!(got.0, cid, "{mode:?}");
        }

        // Unmarked arbitrary canonical content is not active-authority eligible,
        // but stored lookup accepts canonical regardless of shape/activity.
        let mut unmarked_arbitrary = canonical.clone();
        unmarked_arbitrary.content = "other".to_string();
        unmarked_arbitrary.metadata = serde_json::json!({"note":"no domain_registry"});
        let got = select_registry_row(
            ns,
            &cid,
            vec![(cid.clone(), unmarked_arbitrary.clone())],
            RegistryLookupMode::Active { now_ts: now },
        )
        .unwrap();
        assert!(got.is_none());

        // Stored canonical accepted regardless shape/activity.
        let got = select_registry_row(
            ns,
            &cid,
            vec![(cid.clone(), unmarked_arbitrary.clone())],
            RegistryLookupMode::Stored,
        )
        .unwrap()
        .unwrap();
        assert_eq!(got.0, cid);
        assert_eq!(got.1.content, "other");

        let mut retired = canonical.clone();
        retired.metadata["valid_to"] = serde_json::json!(now - 10);
        let got = select_registry_row(
            ns,
            &cid,
            vec![(cid.clone(), retired.clone())],
            RegistryLookupMode::Stored,
        )
        .unwrap()
        .unwrap();
        assert_eq!(got.0, cid);

        // Stored finds inactive marked relocated row.
        let mut inactive_marked = marked.clone();
        inactive_marked.metadata["archived"] = serde_json::json!(true);
        let got = select_registry_row(
            ns,
            &cid,
            vec![("relocated".to_string(), inactive_marked.clone())],
            RegistryLookupMode::Stored,
        )
        .unwrap()
        .unwrap();
        assert_eq!(got.0, "relocated");

        // Ambiguity: >1 qualified noncanonical rows, no qualifying canonical.
        let err = select_registry_row(
            ns,
            &cid,
            vec![
                ("z-row".to_string(), marked.clone()),
                ("a-row".to_string(), marked.clone()),
                ("a-row".to_string(), marked.clone()),
            ],
            RegistryLookupMode::Stored,
        )
        .unwrap_err()
        .to_string();
        assert_eq!(
            err,
            "ambiguous registry rows for namespace 'ns-reg-sel': multiple candidates (a-row, z-row)"
        );

        // Active ambiguity also errors with sorted ids.
        let err = select_registry_row(
            ns,
            &cid,
            vec![
                (cid.clone(), inactive.clone()),
                ("z-row".to_string(), marked.clone()),
                ("a-row".to_string(), marked.clone()),
            ],
            RegistryLookupMode::Active { now_ts: now },
        )
        .unwrap_err()
        .to_string();
        assert_eq!(
            err,
            "ambiguous registry rows for namespace 'ns-reg-sel': multiple candidates (a-row, z-row)"
        );
    }

    #[tokio::test]
    async fn marked_row_limit_keeps_headroom_for_the_canonical_row() {
        // Ladybug lists `max(limit+1, 2)` rows because the canonical row is part
        // of the marked set and can consume a slot. The test store must not
        // truncate to `limit`, or it silently resolves an ambiguity production
        // refuses: canonical inactive + two marked rows is ambiguous.
        use crate::guard::testkit::MockStore;
        let store: Arc<dyn VectorStore> = Arc::new(MockStore::new());
        let ns = "ns-marked-limit";
        let now = 1_800_000_000i64;
        let cid = registry_row_id(ns);
        let mut inactive_canonical = reg_payload(ns, reg_meta_v1(&["a"]));
        inactive_canonical.metadata["archived"] = serde_json::json!(true);
        store
            .upsert(ns, &cid, vec![0.0; 4], inactive_canonical)
            .await
            .unwrap();
        for id in ["z-row-a", "z-row-b"] {
            store
                .upsert(ns, id, vec![0.0; 4], reg_payload(ns, reg_meta_v1(&["b"])))
                .await
                .unwrap();
        }
        let err = find_active_registry_row(store.as_ref(), ns, now)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("ambiguous registry rows"), "{err}");
    }

    #[tokio::test]
    async fn check_domain_governs_by_the_active_row_not_the_stored_canonical() {
        // Disagreement shape: the stored canonical is archived and says
        // `beta`; the active relocated row says `alpha`. Active authority
        // governs, so alpha is registered and beta is not.
        use crate::guard::testkit::MockStore;
        let store: Arc<dyn VectorStore> = Arc::new(MockStore::new());
        let ns = "ns-check-domain-active";
        let cid = registry_row_id(ns);
        let mut canonical = reg_payload(ns, reg_meta_v1(&["beta"]));
        canonical.metadata["archived"] = serde_json::json!(true);
        store
            .upsert(ns, &cid, vec![0.0; 4], canonical)
            .await
            .unwrap();
        store
            .upsert(
                ns,
                "relocated-reg",
                vec![0.0; 4],
                reg_payload(ns, reg_meta_v1(&["alpha"])),
            )
            .await
            .unwrap();
        check_domain(&store, ns, &serde_json::json!("alpha"), false)
            .await
            .unwrap();
        let err = check_domain(&store, ns, &serde_json::json!("beta"), false)
            .await
            .err()
            .expect("beta is not registered");
        assert!(err.contains("domain 'beta' is not registered"), "{err}");
    }

    #[test]
    fn index_row_is_inactive_shared_shape_cases() {
        let now = 1_800_000_000i64;
        assert!(index_row_is_inactive(
            &serde_json::json!({"archived": true}),
            now
        ));
        assert!(index_row_is_inactive(
            &serde_json::json!({"archived": 1}),
            now
        ));
        // String "true" is treated as archived (fail-closed) for parity with explicit retirement markers.
        assert!(index_row_is_inactive(
            &serde_json::json!({"archived": "true"}),
            now
        ));

        assert!(index_row_is_inactive(
            &serde_json::json!({"valid_to": now - 1}),
            now
        ));
        assert!(index_row_is_inactive(
            &serde_json::json!({"valid_to": now as f64 - 1.0}),
            now
        ));
        let past_rfc3339 = chrono::DateTime::<chrono::Utc>::from_timestamp(now - 10, 0)
            .unwrap()
            .to_rfc3339();
        let future_rfc3339 = chrono::DateTime::<chrono::Utc>::from_timestamp(now + 10, 0)
            .unwrap()
            .to_rfc3339();
        assert!(index_row_is_inactive(
            &serde_json::json!({"valid_to": past_rfc3339}),
            now
        ));
        assert!(!index_row_is_inactive(
            &serde_json::json!({"valid_to": future_rfc3339}),
            now
        ));
        assert!(index_row_is_inactive(
            &serde_json::json!({"valid_to": 0}),
            now
        ));
        assert!(index_row_is_inactive(
            &serde_json::json!({"valid_to": "not-a-time"}),
            now
        ));
        assert!(!index_row_is_inactive(
            &serde_json::json!({"valid_to": null}),
            now
        ));
        assert!(!index_row_is_inactive(&serde_json::json!({}), now));

        assert!(index_row_is_inactive(
            &serde_json::json!({"mesh": {"conflict": true}}),
            now
        ));
        assert!(!index_row_is_inactive(
            &serde_json::json!({"mesh": {"conflict": false}}),
            now
        ));
    }

    /// F0500 / PR #733 F12: a registry row that is gone is rebuilt in the
    /// current (v2) shape and not as a v1 string list, so a missing row does
    /// not downgrade the registry every reader parses.
    #[test]
    fn f0500_f12_a_missing_registry_row_rebuilds_as_v2() {
        let ns = "ns-rebuild";
        let out = build_merged_registry_payload(ns, None, &["a".to_string()]);
        assert_eq!(
            out.metadata["domain_registry"]["version"],
            serde_json::json!(2),
            "a rebuilt registry is v2: {}",
            out.metadata
        );
        assert_eq!(
            out.metadata["domain_registry"]["domains"],
            serde_json::json!([{
                "slug": "a",
                "parent": null,
                "aliases": [],
                "concept_iri": null,
            }]),
            "entries, not bare strings: {}",
            out.metadata
        );
    }

    #[test]
    fn build_merged_registry_payload_preserves_existing_fields_and_markers() {
        let ns = "ns-merge";
        let existing = MemoryPayload {
            content: "legacy content".to_string(),
            user_id: "u1".to_string(),
            memory_type: "ontology".to_string(),
            agent_name: Some("agent-x".to_string()),
            location: "loc".to_string(),
            location_lines: "1-2".to_string(),
            metadata: serde_json::json!({
                "domain_registry": {"version": 2, "domains": [{"slug":"a","parent":null,"aliases":[],"concept_iri":null}]},
                "archived": true,
                "valid_to": 123,
                "superseded_by": "newer",
                "custom": {"keep": true}
            }),
        };
        let out = build_merged_registry_payload(ns, Some(&existing), &["b".to_string()]);
        assert_eq!(out.content, "legacy content");
        assert_eq!(out.user_id, "u1");
        assert_eq!(out.memory_type, "ontology");
        assert_eq!(out.agent_name.as_deref(), Some("agent-x"));
        assert_eq!(out.location, "loc");
        assert_eq!(out.location_lines, "1-2");
        assert_eq!(out.metadata.get("archived"), Some(&serde_json::json!(true)));
        assert_eq!(out.metadata.get("valid_to"), Some(&serde_json::json!(123)));
        assert_eq!(
            out.metadata.get("superseded_by"),
            Some(&serde_json::json!("newer"))
        );
        assert_eq!(
            out.metadata.get("custom"),
            Some(&serde_json::json!({"keep": true}))
        );
        let slugs: Vec<String> = registry_domain_entries(&out.metadata)
            .iter()
            .filter_map(|e| e.get("slug").and_then(|s| s.as_str()).map(str::to_string))
            .collect();
        assert_eq!(slugs, vec!["a".to_string(), "b".to_string()]);

        let fresh = build_merged_registry_payload(ns, None, &["z".to_string()]);
        assert_eq!(fresh.content, registry_content(ns));
        assert_eq!(fresh.user_id, "system");
        assert_eq!(fresh.memory_type, "fact");
        assert_eq!(
            fresh.metadata["domain_registry"]["version"],
            serde_json::json!(2)
        );
        assert_eq!(
            fresh.metadata["domain_registry"]["domains"],
            serde_json::json!([{
                "slug": "z",
                "parent": null,
                "aliases": [],
                "concept_iri": null,
            }])
        );
    }

    #[tokio::test]
    async fn stored_lookup_finds_unmarked_inactive_and_conflicting_canonical() {
        use crate::guard::testkit::MockStore;
        use crate::traits::VectorStore;
        let store: Arc<dyn VectorStore> = Arc::new(MockStore::new());
        let ns = "ns-stored-canonical";
        let cid = registry_row_id(ns);

        let mut unmarked = reg_payload(ns, serde_json::json!({"note":"not-registry-shaped"}));
        unmarked.content = "arbitrary".to_string();
        store
            .upsert(ns, &cid, vec![0.0; 4], unmarked.clone())
            .await
            .unwrap();
        let got = find_stored_registry_row(store.as_ref(), ns)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got.0, cid);
        assert_eq!(got.2.content, "arbitrary");

        let mut archived = reg_payload(ns, reg_meta_v1(&["a"]));
        archived.metadata["archived"] = serde_json::json!(true);
        store
            .upsert(ns, &cid, vec![0.0; 4], archived)
            .await
            .unwrap();
        let got = find_stored_registry_row(store.as_ref(), ns)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got.0, cid);
        assert_eq!(
            got.2.metadata.get("archived"),
            Some(&serde_json::json!(true))
        );

        let mut retired = reg_payload(ns, reg_meta_v1(&["a"]));
        retired.metadata["valid_to"] = serde_json::json!(1);
        store.upsert(ns, &cid, vec![0.0; 4], retired).await.unwrap();
        let got = find_stored_registry_row(store.as_ref(), ns)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got.0, cid);

        let mut conflicting = reg_payload(ns, reg_meta_v1(&["a"]));
        conflicting.metadata["mesh"] = serde_json::json!({"conflict": true});
        store
            .upsert(ns, &cid, vec![0.0; 4], conflicting)
            .await
            .unwrap();
        let got = find_stored_registry_row(store.as_ref(), ns)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got.0, cid);
        assert!(crate::synaptic_mesh::conflict::is_conflicting_metadata(
            &got.2.metadata
        ));

        // active authority rejects the conflicting/malformed canonical
        let got = find_registry_row_in_mode(
            store.as_ref(),
            ns,
            RegistryLookupMode::Active {
                now_ts: chrono::Utc::now().timestamp(),
            },
        )
        .await
        .unwrap();
        assert!(got.is_none());
    }

    #[tokio::test]
    async fn stored_lookup_errors_on_multiple_marked_rows() {
        use crate::guard::testkit::MockStore;
        use crate::traits::VectorStore;
        let store: Arc<dyn VectorStore> = Arc::new(MockStore::new());
        let ns = "ns-ambig";
        let p = reg_payload(ns, reg_meta_v1(&["a"]));
        store
            .upsert(ns, "z-row", vec![0.0; 4], p.clone())
            .await
            .unwrap();
        store.upsert(ns, "a-row", vec![0.0; 4], p).await.unwrap();
        let err = find_stored_registry_row(store.as_ref(), ns)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains(
            "ambiguous registry rows for namespace 'ns-ambig': multiple candidates (a-row, z-row)"
        ));
    }

    #[tokio::test]
    async fn cached_project_root_prefers_active_relocated_over_inactive_canonical() {
        use crate::guard::testkit::MockStore;
        use crate::traits::VectorStore;
        let store: Arc<dyn VectorStore> = Arc::new(MockStore::new());
        let ns = "ns-root-canonical";
        let cid = registry_row_id(ns);

        // active canonical with valid shape is readable
        let mut payload = reg_payload(ns, reg_meta_v1(&["a"]));
        payload.metadata["project_root"] = serde_json::json!("/tmp/p1");
        store.upsert(ns, &cid, vec![0.0; 4], payload).await.unwrap();
        let got = cached_project_root(&store, ns).await.unwrap();
        assert_eq!(got.as_deref(), Some("/tmp/p1"));

        // inactive canonical must NOT win over active relocated marked row (P2-1)
        let mut inactive = reg_payload(ns, reg_meta_v1(&["a"]));
        inactive.metadata["project_root"] = serde_json::json!("/tmp/archived");
        inactive.metadata["archived"] = serde_json::json!(true);
        store
            .upsert(ns, &cid, vec![0.0; 4], inactive)
            .await
            .unwrap();
        let mut relocated = reg_payload(ns, reg_meta_v1(&["b"]));
        relocated.metadata["project_root"] = serde_json::json!("/tmp/relocated");
        store
            .upsert(ns, "relocated-reg", vec![0.0; 4], relocated)
            .await
            .unwrap();
        let got = cached_project_root(&store, ns).await.unwrap();
        assert_eq!(got.as_deref(), Some("/tmp/relocated"));

        // inactive canonical alone yields no authoritative scope root
        store.delete(ns, "relocated-reg").await.unwrap();
        let got = cached_project_root(&store, ns).await.unwrap();
        assert_eq!(got, None);
    }

    #[tokio::test]
    async fn write_registry_preserves_canonical_management_and_does_not_unmanage_p3b() {
        // P3(b): strict catalog identity write path must not un-manage a canonical row.
        // Pins same contract as write_registry_locked_preserves_payload_fields_and_inactive_markers_in_place.
        use crate::guard::testkit::{MockStore, StubEmbedder};
        let store: Arc<dyn VectorStore> = Arc::new(MockStore::new());
        let emb: Arc<dyn Embedder> = Arc::new(StubEmbedder);
        let ns = "p3b-ns";
        let canonical = registry_row_id(ns);
        let payload = MemoryPayload {
            content: "Domain registry for p3b-ns".to_string(),
            user_id: "system".to_string(),
            memory_type: "fact".to_string(),
            agent_name: None,
            location: "neurostrata://domain_registry/p3b-ns".to_string(),
            location_lines: String::new(),
            metadata: serde_json::json!({
                "domain_registry": {"version": 2, "domains": ["alpha"]},
                "managed": true,
                "custom": "keep"
            }),
        };
        store
            .upsert(ns, &canonical, vec![0.0; 4], payload)
            .await
            .unwrap();
        let _ = write_registry(&store, &emb, ns, &["beta".to_string()]).await;
        let (_rid, _rt, got) = find_stored_registry_row(store.as_ref(), ns)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            got.metadata.get("managed").and_then(|v| v.as_bool()),
            Some(true)
        );
        assert_eq!(
            got.metadata.get("custom").and_then(|v| v.as_str()),
            Some("keep")
        );
        let domains = registry_domains(&got.metadata);
        assert!(domains.contains(&"alpha".to_string()));
        assert!(domains.contains(&"beta".to_string()));
    }

    #[tokio::test]
    async fn concurrent_write_registry_is_serialized_no_lost_update_p3c() {
        use crate::guard::testkit::{MockStore, StubEmbedder};
        let store: Arc<dyn VectorStore> = Arc::new(MockStore::new());
        let emb: Arc<dyn Embedder> = Arc::new(StubEmbedder);
        let ns = "p3c-ns";
        let s1 = store.clone();
        let e1 = emb.clone();
        let s2 = store.clone();
        let e2 = emb.clone();
        let (a, b) = tokio::join!(
            async move { write_registry(&s1, &e1, ns, &["alpha".to_string()]).await },
            async move { write_registry(&s2, &e2, ns, &["beta".to_string()]).await },
        );
        assert!(
            a.is_none() && b.is_none(),
            "writes should succeed: {a:?} {b:?}"
        );
        let (_rid, _rt, got) = find_stored_registry_row(store.as_ref(), ns)
            .await
            .unwrap()
            .unwrap();
        let domains = registry_domains(&got.metadata);
        assert!(
            domains.contains(&"alpha".to_string()),
            "lost alpha: {domains:?}"
        );
        assert!(
            domains.contains(&"beta".to_string()),
            "lost beta: {domains:?}"
        );
    }

    #[tokio::test]
    async fn write_registry_locked_preserves_payload_fields_and_inactive_markers_in_place() {
        use crate::guard::testkit::{MockStore, StubEmbedder};
        use crate::traits::VectorStore;
        let store: Arc<dyn VectorStore> = Arc::new(MockStore::new());
        let emb: Arc<dyn crate::traits::Embedder> = Arc::new(StubEmbedder);
        let ns = "ns-write-preserve";
        let cid = registry_row_id(ns);
        let existing = MemoryPayload {
            content: "legacy".to_string(),
            user_id: "user-7".to_string(),
            memory_type: "ontology".to_string(),
            agent_name: Some("agent-a".to_string()),
            location: "some/path".to_string(),
            location_lines: "10-20".to_string(),
            metadata: serde_json::json!({
                "domain_registry": {"version":2,"domains":[{"slug":"a","parent":null,"aliases":[],"concept_iri":null}]},
                "archived": true,
                "valid_to": 123,
                "superseded_by": "old",
                "custom": "keep"
            }),
        };
        store
            .upsert(ns, &cid, vec![1.0; 4], existing)
            .await
            .unwrap();
        let err = write_registry_locked(&store, &emb, ns, &["b".to_string()]).await;
        assert!(err.is_none(), "unexpected error: {:?}", err);
        let (_v, landed) = store.get(ns, &cid).await.unwrap().unwrap();
        assert_eq!(landed.content, "legacy");
        assert_eq!(landed.user_id, "user-7");
        assert_eq!(landed.memory_type, "ontology");
        assert_eq!(landed.agent_name.as_deref(), Some("agent-a"));
        assert_eq!(landed.location, "some/path");
        assert_eq!(landed.location_lines, "10-20");
        assert_eq!(
            landed.metadata.get("archived"),
            Some(&serde_json::json!(true))
        );
        assert_eq!(
            landed.metadata.get("valid_to"),
            Some(&serde_json::json!(123))
        );
        assert_eq!(
            landed.metadata.get("superseded_by"),
            Some(&serde_json::json!("old"))
        );
        assert_eq!(
            landed.metadata.get("custom"),
            Some(&serde_json::json!("keep"))
        );
        let slugs = registry_domains(&landed.metadata);
        assert!(slugs.contains(&"a".to_string()));
        assert!(slugs.contains(&"b".to_string()));
        // no duplicate canonical row created
        let rows = store.list(ns, None, None).await.unwrap();
        let reg_rows: Vec<_> = rows
            .into_iter()
            .filter(|r| is_registry_row(&r.payload.metadata) || r.id == cid)
            .collect();
        assert_eq!(reg_rows.len(), 1);
        assert_eq!(reg_rows[0].id, cid);
    }

    #[tokio::test]
    async fn write_registry_locked_updates_relocated_inactive_row_in_place() {
        use crate::guard::testkit::{MockStore, StubEmbedder};
        use crate::traits::VectorStore;
        let store: Arc<dyn VectorStore> = Arc::new(MockStore::new());
        let emb: Arc<dyn crate::traits::Embedder> = Arc::new(StubEmbedder);
        let ns = "ns-write-relocated";
        let relocated_id = "relocated-reg";
        let existing = MemoryPayload {
            content: "legacy".to_string(),
            user_id: "user-9".to_string(),
            memory_type: "ontology".to_string(),
            agent_name: None,
            location: String::new(),
            location_lines: String::new(),
            metadata: serde_json::json!({
                "domain_registry": {"version":1,"domains":["a"]},
                "archived": true,
                "kept": "yes"
            }),
        };
        store
            .upsert(ns, relocated_id, vec![1.0; 4], existing)
            .await
            .unwrap();
        let err = write_registry_locked(&store, &emb, ns, &["b".to_string()]).await;
        assert!(err.is_none(), "unexpected error: {:?}", err);
        let (_v, landed) = store.get(ns, relocated_id).await.unwrap().unwrap();
        assert_eq!(landed.content, "legacy");
        assert_eq!(landed.user_id, "user-9");
        assert_eq!(
            landed.metadata.get("archived"),
            Some(&serde_json::json!(true))
        );
        assert_eq!(landed.metadata.get("kept"), Some(&serde_json::json!("yes")));
        let slugs = registry_domains(&landed.metadata);
        assert!(slugs.contains(&"a".to_string()) && slugs.contains(&"b".to_string()));
        // canonical row was not created as a duplicate
        assert!(store.get(ns, &registry_row_id(ns)).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn doctor_state_writers_update_canonical_unmarked_and_archived_and_preserve() {
        use crate::guard::testkit::MockStore;
        use crate::traits::VectorStore;
        let store: Arc<dyn VectorStore> = Arc::new(MockStore::new());
        let ns = "ns-doctor-unmarked";
        let cid = registry_row_id(ns);
        let mut payload = reg_payload(ns, serde_json::json!({"archived": true, "custom":"keep"}));
        payload.content = "arbitrary".to_string();
        payload.user_id = "u".to_string();
        payload.memory_type = "ontology".to_string();
        store.upsert(ns, &cid, vec![0.0; 4], payload).await.unwrap();
        write_doctor_state(&store, ns, serde_json::json!({"ok":true})).await;
        let (_v, landed) = store.get(ns, &cid).await.unwrap().unwrap();
        assert_eq!(landed.content, "arbitrary");
        assert_eq!(landed.user_id, "u");
        assert_eq!(landed.memory_type, "ontology");
        assert_eq!(
            landed.metadata.get("archived"),
            Some(&serde_json::json!(true))
        );
        assert_eq!(
            landed.metadata.get("custom"),
            Some(&serde_json::json!("keep"))
        );
        assert_eq!(
            landed.metadata.get("doctor_state"),
            Some(&serde_json::json!({"ok":true}))
        );

        let prev = merge_doctor_state_fields(
            &store,
            ns,
            serde_json::Map::from_iter([("x".to_string(), serde_json::json!(1))]),
        )
        .await;
        assert_eq!(prev, Ok(Some(serde_json::json!({"ok":true}))));
        let (_v, landed) = store.get(ns, &cid).await.unwrap().unwrap();
        assert_eq!(
            landed.metadata.get("doctor_state"),
            Some(&serde_json::json!({"ok":true, "x":1}))
        );
        assert_eq!(
            landed.metadata.get("archived"),
            Some(&serde_json::json!(true))
        );
    }

    /// A registry row whose metadata is not an object cannot take the
    /// fields, so the merge says they were not recorded.
    #[tokio::test]
    async fn doctor_state_merge_into_non_object_metadata_is_not_recorded() {
        use crate::guard::testkit::MockStore;
        use crate::traits::VectorStore;
        let store: Arc<dyn VectorStore> = Arc::new(MockStore::new());
        let ns = "ns-doctor-non-object";
        let cid = registry_row_id(ns);
        let mut payload = reg_payload(ns, serde_json::json!({}));
        payload.metadata = serde_json::json!(["not", "an", "object"]);
        store.upsert(ns, &cid, vec![0.0; 4], payload).await.unwrap();

        let result = merge_doctor_state_fields(
            &store,
            ns,
            serde_json::Map::from_iter([("x".to_string(), serde_json::json!(1))]),
        )
        .await;
        let err = result.expect_err("non-object metadata must not report recorded");
        assert_eq!(err.previous, Some(Value::Null));
        assert!(err.error.contains("not an object"), "{}", err.error);
        let (_v, landed) = store.get(ns, &cid).await.unwrap().unwrap();
        assert_eq!(landed.metadata, serde_json::json!(["not", "an", "object"]));
    }

    #[tokio::test]
    async fn doctor_state_merge_prefers_active_relocated_row_over_archived_canonical() {
        use crate::guard::testkit::MockStore;
        use crate::traits::VectorStore;
        let store: Arc<dyn VectorStore> = Arc::new(MockStore::new());
        let ns = "ns-doctor-active-vs-archived";
        let cid = registry_row_id(ns);
        let relocated = "relocated-active-reg";
        store
            .upsert(
                ns,
                &cid,
                vec![0.0; 4],
                reg_payload(ns, serde_json::json!({"archived": true})),
            )
            .await
            .unwrap();
        store
            .upsert(
                ns,
                relocated,
                vec![0.0; 4],
                reg_payload(
                    ns,
                    serde_json::json!({"domain_registry": {"version": 1, "domains": []}}),
                ),
            )
            .await
            .unwrap();

        let res = merge_doctor_state_fields(
            &store,
            ns,
            serde_json::Map::from_iter([(
                "configured_wires".to_string(),
                serde_json::json!(["w1"]),
            )]),
        )
        .await;
        assert!(res.is_ok(), "{res:?}");
        let (_v, active_after) = store.get(ns, relocated).await.unwrap().unwrap();
        let (_v2, archived_after) = store.get(ns, &cid).await.unwrap().unwrap();
        assert_eq!(
            active_after.metadata["doctor_state"]["configured_wires"],
            serde_json::json!(["w1"])
        );
        assert!(
            archived_after.metadata.get("doctor_state").is_none(),
            "archived canonical row must stay untouched when active row exists"
        );
    }

    #[tokio::test]
    async fn doctor_state_merge_refuses_to_overwrite_non_object_doctor_state() {
        use crate::guard::testkit::MockStore;
        use crate::traits::VectorStore;
        let store: Arc<dyn VectorStore> = Arc::new(MockStore::new());
        let ns = "ns-doctor-bad-state";
        let cid = registry_row_id(ns);
        store
            .upsert(
                ns,
                &cid,
                vec![0.0; 4],
                reg_payload(ns, serde_json::json!({"doctor_state": "corrupt"})),
            )
            .await
            .unwrap();

        let err = merge_doctor_state_fields(
            &store,
            ns,
            serde_json::Map::from_iter([("x".to_string(), serde_json::json!(1))]),
        )
        .await
        .expect_err("non-object doctor_state must not be overwritten");
        assert!(err.error.contains("not an object"), "{}", err.error);
        let (_v, landed) = store.get(ns, &cid).await.unwrap().unwrap();
        assert_eq!(
            landed.metadata["doctor_state"],
            serde_json::json!("corrupt")
        );
    }
}
