//! Replaced tasks: refusing work on a replaced row, and the locks a task supersede holds.

use super::*;

/// The task that replaced this one, as its row names it. A blank id names
/// none.
pub(crate) fn replaced_by(payload: &MemoryPayload, now: i64) -> Option<&str> {
    payload
        .metadata
        .get("superseded_by")
        .and_then(Value::as_str)
        .filter(|new| !new.trim().is_empty())
        .filter(|_| gate::is_retired(&payload.metadata, now))
}

/// Whether a supersede replaced this row: its `superseded_by` is set, as
/// the store reads it (any value but null or a blank string). An expiry
/// alone is not a replacement.
pub(crate) fn is_replaced(metadata: &Value) -> bool {
    crate::store::ladybug::is_superseded(metadata)
}

/// Whether a row is out of work for the passes that write to a task on
/// their own (the graph-query count, parked follow-up activation): it was
/// replaced, or it carries an explicit retirement marker as the store reads
/// one ([`crate::store::ladybug::explicit_retirement_marker`]: `retired`
/// true or "true", `lifecycle_state` "superseded" or "tombstoned"). Nothing
/// in the task tools writes those markers; a row that carries one from a
/// hand edit or an import is still history. An expiry alone is not.
pub(crate) fn takes_no_work(metadata: &Value) -> bool {
    is_replaced(metadata) || crate::store::ladybug::explicit_retirement_marker(metadata)
}

/// Why a write to a replaced row is refused, ending with what to do next:
/// `verb` the replacement (Claim, Update, Complete). A retired row whose
/// `superseded_by` is set but is no task id (an array, an object, a number
/// from a hand-edited or imported row) is replaced too, as the store reads
/// it, but names nothing to go to, so the refusal says so instead.
pub(super) async fn refuse_write_to_replaced(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    id: &str,
    payload: &MemoryPayload,
    now: i64,
    verb: &str,
) -> Option<String> {
    if let Some(new) = replaced_by(payload, now) {
        // Name the task that carries the work now, not only the next link:
        // for A -> B -> C a write to A goes to C. When the chain cannot be
        // followed (a missing row, a loop, past the cap), the next link is
        // named, as its own refusal then names the one after. A failed read
        // is said, not taken for the end of the chain.
        return Some(match final_live_task(store, namespace, new, now).await {
            Ok(Some(live)) if live != new => format!(
                "ERROR: task {id} was replaced by {new}, which was replaced in turn; \
                 {live} carries the work now. {verb} {live} instead."
            ),
            Ok(_) => format!("ERROR: task {id} was replaced by {new}. {verb} {new} instead."),
            Err(e) => format!(
                "ERROR: task {id} was replaced by {new}. {verb} {new} instead \
                 (the rest of its replacement chain could not be read: {e:#})."
            ),
        });
    }
    let marker = payload.metadata.get("superseded_by")?;
    (is_replaced(&payload.metadata) && gate::is_retired(&payload.metadata, now)).then(|| {
        format!(
            "ERROR: task {id} was replaced, but its superseded_by ({marker}) names no task id, \
             so it takes no writes, and the task tools cannot change it: repair the stored row \
             so the field names the replacement."
        )
    })
}

/// The locks a task supersede holds from its locked read through the
/// retirement, with the embedding made before they were taken.
pub(crate) struct SupersedeLocks {
    /// The row the first read found: the locks hold its claims.
    pub(crate) locked: String,
    pub(crate) embedded: Option<Vec<f32>>,
    _claims: tokio::sync::OwnedMutexGuard<()>,
    _parents: tokio::sync::OwnedMutexGuard<()>,
}

/// Why a supersede stops when the row it read (`read`) is not the one its
/// task locks name: another spelling can resolve to a different row now (a
/// canonical row stored meanwhile), whose claims these locks do not hold.
pub(crate) fn refuse_other_row(
    locks: Option<&SupersedeLocks>,
    read: &str,
    id: &str,
) -> Option<String> {
    locks
        .filter(|l| l.locked != read)
        .map(|_| changed_while_read(id))
}

/// The refusal of a task supersede whose row changed between its reads
/// (another row read under the lock, or a live task found only on the second
/// read): nothing was written, and the same call may simply be sent again.
pub(crate) fn changed_while_read(id: &str) -> String {
    format!("ERROR: task {id} changed while it was read; nothing was changed. Retry the supersede.")
}

/// Takes a task supersede's locks. A task's replacement copies the old row,
/// which is then retired in favor of it. A claim or update saved in between
/// would be missing from the copy, and a parent move could make a loop once
/// the old id maps to the new one. So a task supersede holds the task's claim
/// lock and the namespace's parent lock (task_update's order) from the read
/// that follows through the retirement. The embed reads only the caller's
/// content, so it runs first and never holds either lock. A row the
/// supersede's checks would refuse is not embedded, so their refusal comes
/// even when the embedder is down; such a row, and any row that is not a
/// live task, takes no locks (`None`). The error is the supersede's reply.
pub(crate) async fn lock_task_supersede(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    id: &str,
    arguments: &Value,
    principal: &str,
    emb: &Arc<dyn crate::traits::Embedder>,
    content: &str,
) -> Result<Option<SupersedeLocks>, String> {
    match crate::server::lookup_effective_row(store.as_ref(), namespace, id).await {
        Err(e) => Err(format!("Failed to read memory {}: {}", id, e)),
        Ok(Some((effective, _, payload)))
            if payload.memory_type == "task"
                && payload.metadata.is_object()
                && !crate::store::ladybug::is_retired_at(
                    &payload.metadata,
                    chrono::Utc::now().timestamp(),
                )
                && arguments.get("contained_by").is_none_or(Value::is_null)
                && (!crate::rebac::has_access_list(&payload.metadata)
                    || crate::rebac::can_write_memory(
                        principal,
                        &payload.user_id,
                        &payload.metadata,
                    )) =>
        {
            let embedded = match emb.embed(content).await {
                Ok(v) => v,
                Err(e) => {
                    return Err(format!(
                        "Failed to embed the new content, nothing was changed: {}",
                        e
                    ));
                }
            };
            let (claims, parents) = (claim_lock(&effective), parent_lock(namespace));
            let _claims = claims.lock_owned().await;
            let _parents = parents.lock_owned().await;
            Ok(Some(SupersedeLocks {
                locked: effective,
                embedded: Some(embedded),
                _claims,
                _parents,
            }))
        }
        _ => Ok(None),
    }
}

/// The first live task in the replacement chain that starts at `first`, read
/// one row at a time (the refusal has no listing to hand to
/// [`gate::live_successor`], which walks a slice). Bounded by
/// [`gate::MAX_CHAIN`] and loop-safe. `Ok(None)` when no live task ends the
/// chain: a missing row, a live row that is not a task, a link with no
/// task-id successor, a loop, or the cap. A failed read is an `Err`.
async fn final_live_task(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    first: &str,
    now: i64,
) -> anyhow::Result<Option<String>> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut current = first.to_string();
    for _ in 0..gate::MAX_CHAIN {
        if !seen.insert(current.clone()) {
            return Ok(None);
        }
        let Some((_, row)) = store.get(namespace, &current).await? else {
            return Ok(None);
        };
        if !gate::is_retired(&row.metadata, now) {
            return Ok((row.memory_type == "task").then_some(current));
        }
        let Some(next) = row
            .metadata
            .get("superseded_by")
            .and_then(Value::as_str)
            .filter(|next| !next.trim().is_empty())
        else {
            return Ok(None);
        };
        current = next.to_string();
    }
    Ok(None)
}
