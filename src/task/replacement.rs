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

/// Why a write to a replaced row is refused, ending with what to do next:
/// `verb` the replacement (Claim, Update, Complete). A retired row whose
/// `superseded_by` is set but is no task id (an array, an object, a number
/// from a hand-edited or imported row) is replaced too, as the store reads
/// it, but names nothing to go to, so the refusal says so instead.
pub(super) fn refuse_write_to_replaced(
    id: &str,
    payload: &MemoryPayload,
    now: i64,
    verb: &str,
) -> Option<String> {
    if let Some(new) = replaced_by(payload, now) {
        return Some(format!(
            "ERROR: task {id} was replaced by {new}. {verb} {new} instead."
        ));
    }
    let marker = payload.metadata.get("superseded_by")?;
    let unreadable = match marker {
        Value::Null => false,
        Value::String(s) => !s.trim().is_empty(),
        _ => true,
    };
    (unreadable && gate::is_retired(&payload.metadata, now)).then(|| {
        format!(
            "ERROR: task {id} was replaced, but its superseded_by ({marker}) names no task id, \
             so it takes no writes. Fix that field to name the replacement."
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
        .map(|_| changed_while_read(id, "supersede"))
}

/// The refusal of a task write whose row changed between its reads (another
/// row read under the lock, or a live task found only on the second read):
/// nothing was written, and the same call may simply be sent again.
pub(crate) fn changed_while_read(id: &str, verb: &str) -> String {
    format!("Task {id} changed while it was read; nothing was changed. Retry the {verb}.")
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

/// Why a read under a held claim lock gave no row to write.
pub(super) enum LockedRead {
    Failed(String),
    /// The id resolved to this other row, whose claims the lock does not hold.
    Elsewhere(String),
}

impl LockedRead {
    /// The reply for a write that read no row it may change.
    pub(super) fn refusal(self, id: &str, verb: &str) -> String {
        match self {
            LockedRead::Failed(e) => e,
            LockedRead::Elsewhere(_) => changed_while_read(id, verb),
        }
    }
}

/// The task at `locked_id`, read under that id's claim lock, which the caller
/// holds. Another spelling can resolve to a different row (a canonical row
/// stored meanwhile); a write there would run under the wrong lock, so that
/// row is named instead of returned.
pub(super) async fn load_locked(
    store: &Arc<dyn VectorStore>,
    namespace: &str,
    locked_id: &str,
) -> Result<(Task, Vec<f32>), LockedRead> {
    match load_task(store, namespace, locked_id).await {
        Ok((task, _)) if task.id != locked_id => Err(LockedRead::Elsewhere(task.id)),
        Ok(found) => Ok(found),
        Err(e) => Err(LockedRead::Failed(e)),
    }
}
