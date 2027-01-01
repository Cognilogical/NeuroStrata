use super::escape_ladybug_string;
use super::estimate_field_row_bytes;
use super::LadybugStore;
use super::RowResult;
use anyhow::Result;

/// IntakeStore implementation for LadybugStore (PQTH durable intake ledger).
#[async_trait::async_trait]
impl crate::traits::IntakeStore for LadybugStore {
    async fn create_receipt(
        &self,
        request: crate::task::intake::CreateReceiptRequest,
    ) -> Result<crate::task::intake::CreateReceiptResult, String> {
        let namespace = request.namespace.clone();
        let source_digest = request.source_digest.clone();
        let text = request.text.clone();
        let source_kind = request.source_kind;
        let source_revision = request.source_revision.clone();

        // Generate receipt ID deterministically from namespace + source_digest
        let receipt_id = crate::task::intake::generate_receipt_id(&namespace, &source_digest);

        // Process text through M2 lexical detector
        let detected_intents = crate::task::intake::process_intake_text(&text);

        // Create candidates from detected intents
        let candidates = crate::task::intake::create_candidates_from_intents(
            &namespace,
            &receipt_id,
            &request,
            detected_intents.clone(),
        );

        let now = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
        // Clone values needed for both receipt construction and safe strings
        let source_revision_for_receipt = source_revision.clone();
        let source_digest_for_receipt = source_digest.clone();
        let detected_intents_for_receipt = detected_intents.clone();
        let text_for_receipt = text.clone();
        let now_for_receipt = now.clone();

        let receipt = crate::task::intake::IntakeReceipt {
            id: receipt_id.clone(),
            namespace: namespace.clone(),
            source_kind,
            source_revision: source_revision_for_receipt,
            source_digest: source_digest_for_receipt,
            detected_intents: detected_intents_for_receipt,
            raw_text: text_for_receipt,
            created_at: now_for_receipt,
        };

        // Serialize detected intents for storage
        let intents_json = match serde_json::to_string(&detected_intents) {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!("failed to serialize detected_intents for storage: {e}");
                String::new()
            }
        };
        let safe_intents = escape_ladybug_string(&intents_json);
        let safe_raw_text = escape_ladybug_string(&text);
        let safe_receipt_id = escape_ladybug_string(&receipt_id);
        let safe_ns = escape_ladybug_string(&namespace);
        let safe_source_kind = escape_ladybug_string(&format!("{:?}", source_kind).to_lowercase());
        let safe_source_revision = escape_ladybug_string(&source_revision);
        let safe_source_digest = escape_ladybug_string(&source_digest);
        let safe_created_at = escape_ladybug_string(&now);

        // Transactional write: receipt + candidates atomically
        let candidates_clone = candidates.clone();
        // #453: the receipt and every candidate are real inserted rows; pay
        // for all of them at admission instead of bypassing the cap.
        // Every persisted receipt column pays: the source kind, revision,
        // and digest strings are stored verbatim and can be arbitrarily
        // large, so they belong in the estimate alongside the text.
        let source_kind_stored = format!("{:?}", source_kind).to_lowercase();
        let mut incoming = estimate_field_row_bytes(&[
            &receipt_id,
            &namespace,
            &source_kind_stored,
            &source_revision,
            &source_digest,
            &intents_json,
            &text,
            &now,
        ]);
        let mut serialized_candidates: Vec<(String, String, String)> =
            Vec::with_capacity(candidates.len());
        for cand in &candidates {
            incoming = incoming.saturating_add(estimate_field_row_bytes(&[
                &cand.id,
                &cand.receipt_id,
                &cand.title,
                cand.description.as_deref().unwrap_or(""),
                &cand.created_at,
                &cand.updated_at,
                &cand.candidate_kind,
                &cand.kind,
                &format!("{:?}", cand.review_state),
                &format!("{:?}", cand.disposition),
                cand.task_id.as_deref().unwrap_or(""),
                cand.category.as_deref().unwrap_or(""),
                cand.extractor_fingerprint.as_deref().unwrap_or(""),
            ]));
            // These three columns are serialized JSON written verbatim; a
            // large payload or provenance span must be paid for at admission.
            let payload_json = serde_json::to_string(&cand.payload).map_err(|e| {
                format!("Failed to serialize intake candidate '{}': {}", cand.id, e)
            })?;
            let source_span_json = match &cand.source_span {
                Some(v) => serde_json::to_string(v).map_err(|e| {
                    format!("Failed to serialize intake candidate '{}': {}", cand.id, e)
                })?,
                None => String::new(),
            };
            let provenance_json = match &cand.provenance {
                Some(v) => serde_json::to_string(v).map_err(|e| {
                    format!("Failed to serialize intake candidate '{}': {}", cand.id, e)
                })?,
                None => String::new(),
            };
            incoming = incoming.saturating_add(payload_json.len() as u64);
            incoming = incoming.saturating_add(source_span_json.len() as u64);
            incoming = incoming.saturating_add(provenance_json.len() as u64);
            serialized_candidates.push((payload_json, source_span_json, provenance_json));
        }
        self.write_with_deadline_within_cap(
            "creating intake receipt and candidates",
            Some(incoming),
            move |conn| {
            // Insert receipt
            let receipt_query = format!(
                "MERGE (r:IntakeReceipt {{id: '{}'}})
                 ON CREATE SET r.namespace = '{}', r.source_kind = '{}', r.source_revision = '{}',
                     r.source_digest = '{}', r.detected_intents = '{}', r.raw_text = '{}', r.created_at = '{}'",
                safe_receipt_id, safe_ns, safe_source_kind, safe_source_revision,
                safe_source_digest, safe_intents, safe_raw_text, safe_created_at
            );
            conn.query(&receipt_query)?;

            // Insert candidates
            for (cand, (payload_json, source_span_json, provenance_json)) in
                candidates_clone.iter().zip(serialized_candidates.iter())
            {
                let safe_cand_id = escape_ladybug_string(&cand.id);
                let safe_receipt_id = escape_ladybug_string(&cand.receipt_id);
                let safe_title = escape_ladybug_string(&cand.title);
                let safe_desc = cand
                    .description
                    .as_ref()
                    .map(|d| escape_ladybug_string(d))
                    .unwrap_or_default();
                let safe_review_state =
                    escape_ladybug_string(&format!("{:?}", cand.review_state).to_lowercase());
                let safe_disposition =
                    escape_ladybug_string(&format!("{:?}", cand.disposition).to_lowercase());
                let safe_task_id = cand
                    .task_id
                    .as_ref()
                    .map(|t| escape_ladybug_string(t))
                    .unwrap_or_default();
                let safe_created = escape_ladybug_string(&cand.created_at);
                let safe_updated = escape_ladybug_string(&cand.updated_at);
                let safe_kind = escape_ladybug_string(&cand.candidate_kind);
                let safe_payload = escape_ladybug_string(payload_json);
                let safe_span = escape_ladybug_string(source_span_json);
                let safe_fp = escape_ladybug_string(
                    &cand.extractor_fingerprint.clone().unwrap_or_default(),
                );
                let safe_conf = cand.confidence.unwrap_or(0.0);
                let safe_cand_kind = escape_ladybug_string(&cand.kind);
                let safe_category = cand
                    .category
                    .as_ref()
                    .map(|c| escape_ladybug_string(c))
                    .unwrap_or_default();
                let safe_provenance = escape_ladybug_string(provenance_json);

                let cand_query = format!(
                    "MERGE (c:IntakeCandidate {{id: '{}' }})\n                     ON CREATE SET c.namespace = '{}', c.receipt_id = '{}', c.title = '{}',\n                         c.description = '{}', c.review_state = '{}', c.disposition = '{}',\n                         c.task_id = '{}', c.cas_version = {}, c.created_at = '{}', c.updated_at = '{}',\n                         c.candidate_kind = '{}', c.kind = '{}', c.category = '{}', c.provenance = '{}',
                         c.payload = '{}', c.confidence = {}, c.source_span = '{}', c.extractor_fingerprint = '{}'",
                    safe_cand_id, safe_ns, safe_receipt_id, safe_title, safe_desc,
                    safe_review_state, safe_disposition, safe_task_id, cand.cas_version,
                    safe_created, safe_updated, safe_kind, safe_cand_kind, safe_category, safe_provenance,
                    safe_payload, safe_conf, safe_span, safe_fp
                );
                conn.query(&cand_query)?;
            }

            Ok(())
        },
        )
        .await
        .map_err(|e| format!("Failed to create intake receipt: {}", e))?;

        let candidate_count = candidates.len();
        Ok(crate::task::intake::CreateReceiptResult {
            receipt,
            candidates,
            candidate_count,
        })
    }

    async fn list_receipts(
        &self,
        request: crate::task::intake::ListReceiptsRequest,
    ) -> Result<crate::task::intake::IntakeListResponse<crate::task::intake::IntakeReceipt>, String>
    {
        let namespace = request.namespace.clone();
        let limit = request.limit.unwrap_or(50);
        let offset = request.offset.unwrap_or(0);

        self.with_conn(move |conn| {
            let safe_ns = escape_ladybug_string(&namespace);

            // Get total count
            let count_query = format!(
                "MATCH (r:IntakeReceipt) WHERE r.namespace = '{}' RETURN count(r)",
                safe_ns
            );
            let total: i64 = conn
                .query(&count_query)?
                .next()
                .map(|row| row.row_result())
                .transpose()?
                .and_then(|row| format!("{}", row[0]).parse().ok())
                .unwrap_or(0);

            if limit == 0 {
                return Ok(crate::task::intake::IntakeListResponse {
                    namespace: namespace.clone(),
                    count: 0,
                    total: total as usize,
                    offset,
                    limit,
                    items: Vec::new(),
                });
            }

            // Get paginated results
            let query = format!(
                "MATCH (r:IntakeReceipt) WHERE r.namespace = '{}' RETURN r.id, r.namespace, r.source_kind, r.source_revision, r.source_digest, r.detected_intents, r.raw_text, r.created_at ORDER BY r.created_at DESC LIMIT {}",
                safe_ns,
                offset.saturating_add(limit)
            );
            let mut results = Vec::new();
            for row in conn.query(&query)?.skip(offset).take(limit) {
                let row = row.row_result()?;
                let id: String = format!("{}", row[0]);
                let ns: String = format!("{}", row[1]);
                let source_kind_str: String = format!("{}", row[2]);
                let source_revision: String = format!("{}", row[3]);
                let source_digest: String = format!("{}", row[4]);
                let detected_intents_str: String = format!("{}", row[5]);
                let raw_text: String = format!("{}", row[6]);
                let created_at: String = format!("{}", row[7]);

                let source_kind = match source_kind_str.as_str() {
                    "conversation" => crate::task::intake::SourceKind::Conversation,
                    "manual" => crate::task::intake::SourceKind::Manual,
                    "imported" => crate::task::intake::SourceKind::Imported,
                    "tool" => crate::task::intake::SourceKind::Tool,
                    _ => crate::task::intake::SourceKind::Conversation,
                };

                let detected_intents: Vec<crate::task::intake::DetectedIntent> =
                    parse_detected_intents(&detected_intents_str, &id)?;

                results.push(crate::task::intake::IntakeReceipt {
                    id,
                    namespace: ns,
                    source_kind,
                    source_revision,
                    source_digest,
                    detected_intents,
                    raw_text,
                    created_at,
                });
            }

            Ok(crate::task::intake::IntakeListResponse {
                namespace,
                count: results.len(),
                total: total as usize,
                offset,
                limit,
                items: results,
            })
        })
        .await
        .map_err(|e| format!("Failed to list receipts: {}", e))
    }

    async fn list_candidates(
        &self,
        request: crate::task::intake::ListCandidatesRequest,
    ) -> Result<crate::task::intake::IntakeListResponse<crate::task::intake::IntakeCandidate>, String>
    {
        let namespace = request.namespace.clone();
        let limit = request.limit.unwrap_or(50);
        let offset = request.offset.unwrap_or(0);
        let review_state_filter = request.review_state;
        let disposition_filter = request.disposition;

        self.with_conn(move |conn| {
            let safe_ns = escape_ladybug_string(&namespace);

            // Build WHERE clause for filters
            let mut where_clauses = vec![format!("c.namespace = '{}'", safe_ns)];
            if let Some(rs) = review_state_filter {
                where_clauses.push(format!("c.review_state = '{}'", escape_ladybug_string(&format!("{:?}", rs).to_lowercase())));
            }
            if let Some(d) = disposition_filter {
                where_clauses.push(format!("c.disposition = '{}'", escape_ladybug_string(&format!("{:?}", d).to_lowercase())));
            }
            let where_clause = where_clauses.join(" AND ");

            // Get total count
            let count_query = format!(
                "MATCH (c:IntakeCandidate) WHERE {} RETURN count(c)",
                where_clause
            );
            let total: i64 = conn
                .query(&count_query)?
                .next()
                .map(|row| row.row_result())
                .transpose()?
                .and_then(|row| format!("{}", row[0]).parse().ok())
                .unwrap_or(0);

            if limit == 0 {
                return Ok(crate::task::intake::IntakeListResponse {
                    namespace: namespace.clone(),
                    count: 0,
                    total: total as usize,
                    offset,
                    limit,
                    items: Vec::new(),
                });
            }

            // Get paginated results
            let query = format!(
                "MATCH (c:IntakeCandidate) WHERE {} RETURN c.id, c.namespace, c.receipt_id, c.title, c.description, c.review_state, c.disposition, c.task_id, c.cas_version, c.created_at, c.updated_at, c.candidate_kind, c.kind, c.category, c.provenance, c.payload, c.confidence, c.source_span, c.extractor_fingerprint ORDER BY c.created_at DESC, c.id ASC LIMIT {}",
                where_clause,
                offset.saturating_add(limit)
            );
            let mut results = Vec::new();
            for row in conn.query(&query)?.skip(offset).take(limit) {
                let row = row.row_result()?;
                let id: String = format!("{}", row[0]);
                let ns: String = format!("{}", row[1]);
                let receipt_id: String = format!("{}", row[2]);
                let title: String = format!("{}", row[3]);
                let description: String = format!("{}", row[4]);
                let review_state_str: String = format!("{}", row[5]);
                let disposition_str: String = format!("{}", row[6]);
                let task_id: String = format!("{}", row[7]);
                let cas_version: i64 = format!("{}", row[8]).parse().unwrap_or(1);
                let created_at: String = format!("{}", row[9]);
                let updated_at: String = format!("{}", row[10]);
                let candidate_kind: String = format!("{}", row[11]);
                let kind: String = format!("{}", row[12]);
                let category_str: String = format!("{}", row[13]);
                let provenance_str: String = format!("{}", row[14]);
                let payload_str: String = format!("{}", row[15]);
                let confidence: Option<f64> = format!("{}", row[16]).parse().ok();
                let source_span_str: String = format!("{}", row[17]);
                let extractor_fingerprint: Option<String> = {
                    let s = format!("{}", row[18]);
                    if s.is_empty() || s.eq_ignore_ascii_case("null") { None } else { Some(s) }
                };

                let review_state = match review_state_str.as_str() {
                    "pending" => crate::task::intake::ReviewState::Pending,
                    "inreview" => crate::task::intake::ReviewState::InReview,
                    "accepted" => crate::task::intake::ReviewState::Accepted,
                    "dismissed" => crate::task::intake::ReviewState::Dismissed,
                    _ => crate::task::intake::ReviewState::Pending,
                };

                let disposition = match disposition_str.as_str() {
                    "pending" => crate::task::intake::Disposition::Pending,
                    "created" => crate::task::intake::Disposition::Created,
                    "linked" => crate::task::intake::Disposition::Linked,
                    "promoted" => crate::task::intake::Disposition::Promoted,
                    "dismissed" => crate::task::intake::Disposition::Dismissed,
                    _ => crate::task::intake::Disposition::Pending,
                };

                results.push(crate::task::intake::IntakeCandidate {
                    id,
                    namespace: ns,
                    receipt_id,
                    title,
                    description: if description.is_empty() || description.eq_ignore_ascii_case("null") { None } else { Some(description) },
                    review_state,
                    disposition,
                    task_id: if task_id.is_empty() || task_id.eq_ignore_ascii_case("null") { None } else { Some(task_id) },
                    cas_version: cas_version as u64,
                    created_at,
                    updated_at,
                    candidate_kind: if candidate_kind.is_empty() || candidate_kind.eq_ignore_ascii_case("null") { "task".to_string() } else { candidate_kind },
                    kind: if kind.is_empty() || kind.eq_ignore_ascii_case("null") { "task_obligation".to_string() } else { kind },
                    category: if category_str.is_empty() || category_str.eq_ignore_ascii_case("null") { None } else { Some(category_str) },
                    payload: serde_json::from_str(&payload_str).unwrap_or(serde_json::Value::Null),
                    confidence,
                    source_span: if source_span_str.is_empty() || source_span_str.eq_ignore_ascii_case("null") { None } else { serde_json::from_str(&source_span_str).ok() },
                    provenance: if provenance_str.is_empty() || provenance_str.eq_ignore_ascii_case("null") { None } else { serde_json::from_str(&provenance_str).ok() },
                    extractor_fingerprint,
                });
            }

            Ok(crate::task::intake::IntakeListResponse {
                namespace,
                count: results.len(),
                total: total as usize,
                offset,
                limit,
                items: results,
            })
        })
        .await
        .map_err(|e| format!("Failed to list candidates: {}", e))
    }

    async fn resolve_candidate(
        &self,
        request: crate::task::intake::ResolveCandidateRequest,
    ) -> Result<crate::task::intake::ResolveCandidateResult, String> {
        let namespace = request.namespace.clone();
        let candidate_id = request.candidate_id.clone();
        let disposition = request.disposition;
        let task_id = request.task_id.clone();
        let task_id_for_closure = task_id.clone();
        let cas_version = request.cas_version;

        // #453: a disposition rewrite is a growing metadata write, not a
        // maintenance deletion; it goes through the byte-cap admission.
        let incoming = estimate_field_row_bytes(&[
            &namespace,
            &candidate_id,
            task_id.as_deref().unwrap_or(""),
        ]);
        self.write_with_deadline_within_cap(
            "resolving intake candidate",
            Some(incoming),
            move |conn| {
            let safe_ns = escape_ladybug_string(&namespace);
            let safe_cand_id = escape_ladybug_string(&candidate_id);
            let safe_disposition = escape_ladybug_string(&format!("{:?}", disposition).to_lowercase());
            let safe_task_id = task_id_for_closure.as_ref().map(|t| escape_ladybug_string(t)).unwrap_or_default();
            let new_version = cas_version + 1;
            let now = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
            let safe_updated = escape_ladybug_string(&now);

            // For "created" and "linked" dispositions, verify the task_id refers
            // to a real task in the Memory table (memory_type = 'task') in the
            // same namespace. Reject missing/blank/wrong-namespace/non-task IDs
            // (R8: a `linked` disposition must not point at a missing or
            // cross-namespace task either).
            if matches!(
                disposition,
                crate::task::intake::Disposition::Created | crate::task::intake::Disposition::Linked
            ) {
                if safe_task_id.is_empty() {
                    return Err(anyhow::anyhow!(
                        "task_id is required for 'created'/'linked' disposition"
                    ));
                }
                let task_check = format!(
                    "MATCH (m:Memory) WHERE m.id = '{}' AND m.namespace = '{}' AND m.memory_type = 'task' RETURN m.id",
                    safe_task_id, safe_ns
                );
                let mut task_result = conn.query(&task_check)?;
                if task_result.next().map(|r| r.row_result()).transpose()?.is_none() {
                    return Err(anyhow::anyhow!(
                        "task_id '{}' does not refer to an existing task in namespace '{}'",
                        task_id_for_closure.as_deref().unwrap_or(""),
                        namespace
                    ));
                }
            }

            // CAS: only update if cas_version matches
            let query = format!(
                "MATCH (c:IntakeCandidate) WHERE c.id = '{}' AND c.namespace = '{}' AND c.cas_version = {} SET c.disposition = '{}', c.task_id = '{}', c.cas_version = {}, c.updated_at = '{}', c.review_state = '{}' RETURN c.id",
                safe_cand_id, safe_ns, cas_version, safe_disposition, safe_task_id, new_version, safe_updated,
                if disposition == crate::task::intake::Disposition::Dismissed { "dismissed" } else { "accepted" }
            );
            let mut result = conn.query(&query)?;

            if result.next().map(|r| r.row_result()).transpose()?.is_none() {
                // Check if candidate exists but version mismatch
                let check_query = format!(
                    "MATCH (c:IntakeCandidate) WHERE c.id = '{}' AND c.namespace = '{}' RETURN c.cas_version",
                    safe_cand_id, safe_ns
                );
                let mut check_result = conn.query(&check_query)?;
                if let Some(row) = check_result.next().map(|r| r.row_result()).transpose()? {
                    let current_version: i64 = format!("{}", row[0]).parse().unwrap_or(0);
                    return Err(anyhow::anyhow!("CAS conflict: expected version {}, found {}", cas_version, current_version));
                }
                return Err(anyhow::anyhow!("Candidate not found: {}", candidate_id));
            }

            // Fetch updated candidate
            let fetch_query = format!(
                "MATCH (c:IntakeCandidate) WHERE c.id = '{}' AND c.namespace = '{}' RETURN c.id, c.namespace, c.receipt_id, c.title, c.description, c.review_state, c.disposition, c.task_id, c.cas_version, c.created_at, c.updated_at, c.candidate_kind, c.payload, c.confidence, c.source_span, c.extractor_fingerprint, c.kind, c.category, c.provenance",
                safe_cand_id, safe_ns
            );
            let mut fetch_result = conn.query(&fetch_query)?;
            let row = fetch_result.next().ok_or_else(|| anyhow::anyhow!("Candidate not found after update: {}", candidate_id))?.row_result()?;

            let id: String = format!("{}", row[0]);
            let ns: String = format!("{}", row[1]);
            let receipt_id: String = format!("{}", row[2]);
            let title: String = format!("{}", row[3]);
            let description: String = format!("{}", row[4]);
            let review_state_str: String = format!("{}", row[5]);
            let disposition_str: String = format!("{}", row[6]);
            let task_id_db: String = format!("{}", row[7]);
            let cas_version_db: i64 = format!("{}", row[8]).parse().unwrap_or(new_version as i64);
            let created_at: String = format!("{}", row[9]);
            let updated_at: String = format!("{}", row[10]);
            let candidate_kind: String = format!("{}", row[11]);
            let payload_str: String = format!("{}", row[12]);
            let confidence: Option<f64> = format!("{}", row[13]).parse().ok();
            let source_span_str: String = format!("{}", row[14]);
            let extractor_fingerprint: Option<String> = {
                let s = format!("{}", row[15]);
                if s.is_empty() || s.eq_ignore_ascii_case("null") { None } else { Some(s) }
            };
            let kind_db: String = format!("{}", row[16]);
            let category_db: String = format!("{}", row[17]);
            let provenance_db: String = format!("{}", row[18]);

            let review_state = match review_state_str.as_str() {
                "pending" => crate::task::intake::ReviewState::Pending,
                "inreview" => crate::task::intake::ReviewState::InReview,
                "accepted" => crate::task::intake::ReviewState::Accepted,
                "dismissed" => crate::task::intake::ReviewState::Dismissed,
                _ => crate::task::intake::ReviewState::Pending,
            };

            let disposition_enum = match disposition_str.as_str() {
                "pending" => crate::task::intake::Disposition::Pending,
                "created" => crate::task::intake::Disposition::Created,
                "linked" => crate::task::intake::Disposition::Linked,
                "promoted" => crate::task::intake::Disposition::Promoted,
                "dismissed" => crate::task::intake::Disposition::Dismissed,
                _ => crate::task::intake::Disposition::Pending,
            };

            let candidate = crate::task::intake::IntakeCandidate {
                id,
                namespace: ns,
                receipt_id,
                title,
                description: if description.is_empty() || description.eq_ignore_ascii_case("null") { None } else { Some(description) },
                review_state,
                disposition: disposition_enum,
                task_id: if task_id_db.is_empty() || task_id_db.eq_ignore_ascii_case("null") { None } else { Some(task_id_db) },
                cas_version: cas_version_db as u64,
                created_at,
                updated_at,
                candidate_kind: if candidate_kind.is_empty() || candidate_kind.eq_ignore_ascii_case("null") { "task".to_string() } else { candidate_kind },
                kind: if kind_db.is_empty() || kind_db.eq_ignore_ascii_case("null") { "task_obligation".to_string() } else { kind_db },
                category: if category_db.is_empty() || category_db.eq_ignore_ascii_case("null") { None } else { Some(category_db) },
                payload: serde_json::from_str(&payload_str).unwrap_or(serde_json::Value::Null),
                confidence,
                source_span: if source_span_str.is_empty() || source_span_str.eq_ignore_ascii_case("null") { None } else { serde_json::from_str(&source_span_str).ok() },
                provenance: if provenance_db.is_empty() || provenance_db.eq_ignore_ascii_case("null") { None } else { serde_json::from_str(&provenance_db).ok() },
                extractor_fingerprint,
            };

            Ok(crate::task::intake::ResolveCandidateResult {
                candidate: candidate.clone(),
                task_created: disposition == crate::task::intake::Disposition::Created,
                task_id: task_id_for_closure.clone(),
            })
        },
        )
        .await
        .map_err(|e| format!("Failed to resolve candidate: {}", e))
    }
}

fn parse_detected_intents(
    detected_intents_str: &str,
    receipt_id: &str,
) -> anyhow::Result<Vec<crate::task::intake::DetectedIntent>> {
    if detected_intents_str.trim().is_empty() {
        Ok(Vec::new())
    } else {
        serde_json::from_str(detected_intents_str).map_err(|e| {
            anyhow::anyhow!(
                "corrupt detected_intents JSON for intake receipt '{}': {}",
                receipt_id,
                e
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::parse_detected_intents;

    #[test]
    fn list_receipts_errors_on_corrupt_detected_intents_json() {
        let err = parse_detected_intents("{not-json", "receipt-123").unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("corrupt detected_intents JSON for intake receipt 'receipt-123'"));
    }
}
