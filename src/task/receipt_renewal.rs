//! Post-dispatch receipt attribution and claim renewal.

use super::{
    check_namespace, claim, current_session_id, gate, receipt_ledger_root, resolve, tool_receipts,
    Status,
};
use crate::traits::{SearchResult, VectorStore};
use std::sync::Arc;

/// Record a fully-specified POST-DISPATCH receipt. This is the ONLY function
/// that writes `events[]` receipts; every outcome field comes from the real
/// handler response. It keeps a caller-supplied `task_id` for attribution and
/// otherwise falls back to the stable active in-progress task, then bumps the
/// additive-only `tool_invocations` counter. Legacy
/// `queries[]` rows and the `graph_queries_count`/`graph_queried` stamps belong
/// exclusively to the handler-internal recorders. Receipts stay in the local
/// JSON ledger — never memory rows, so no ReBAC or mesh surface sees them.
///
/// `caller_root` drives attribution and the ledger root. `renewal_folder`
/// alone picks which of the session's claims a due renewal goes to and binds
/// that renewal to the claim's folder; most tools pass `caller_root` again.
/// A file lookup passes its explicit `project_root` only: the stdio proxy
/// injects its own `cwd`, which need not be the claim's worktree. `None`
/// renews the session's claim picked without a folder (no folder check in
/// `resolve::renew_seen_at`) and also the session's own claim recorded in
/// `caller_root`, when that is another task. `session_folder` is the folder
/// the session runs in (the stdio proxy's `cwd`): a claim this call revives
/// signs the session there too, so its next end report from there passes.
pub async fn record_tool_receipt_renewing_from(
    store: &Arc<dyn VectorStore>,
    mut fields: tool_receipts::ReceiptFields,
    caller_root: Option<&str>,
    renewal_folder: Option<&str>,
    session_folder: Option<&str>,
) {
    if check_namespace(&fields.namespace).is_err() {
        return;
    }
    let ns = crate::server::resolve_namespace(store, &fields.namespace).await;

    // Review fix round 2: ATTRIBUTION ONLY. Never touch `graph_queries_count`,
    // `graph_queried` or `recent_queries`; those belong exclusively to the
    // handler-internal recorders, and bumping them here double-counts a dispatch.
    //
    // Panel C15: a non-empty `fields.task_id` is the caller's real task context
    // and always wins. The generic MCP dispatch forwards no task id, but it does
    // carry a session id and a caller root. When no id is supplied, attribute the
    // receipt to the task that actually made the call: with a session, the one
    // resolver `handle_guard_validate` and the snapshot also ask; without one,
    // worktree > lowest-id, the lowest id
    // winning within a tier, so attribution stays deterministic regardless of
    // the order `store.list` returned. Receipt attribution is telemetry only (never a
    // gate/quota), so this sharpens accuracy without opening any work.
    if fields.task_id.is_empty() {
        let now = chrono::Utc::now().timestamp();
        if let Ok(rows) = store.list(&ns, None, Some("task")).await {
            let is_active = |r: &SearchResult| {
                gate::is_task(r)
                    && !gate::is_retired(&r.payload.metadata, now)
                    && gate::task_status(r) == Status::InProgress
            };
            let pick = |matches: &dyn Fn(&SearchResult) -> bool| {
                rows.iter()
                    .filter(|r| is_active(r) && matches(r))
                    .min_by(|a, b| a.id.cmp(&b.id))
                    .map(|r| r.id.clone())
            };
            // The process-local id stands in for a call that named no session.
            let session = fields.session_id.trim();
            let session =
                (!session.is_empty() && session != current_session_id()).then_some(session);
            let worktree = caller_root.map(str::trim).filter(|w| !w.is_empty());
            let attributed = match session {
                // A call that names its session asks the one resolver.
                Some(session_id) => {
                    let caller = resolve::Caller {
                        session_id,
                        folder: worktree,
                        agent_id: None,
                    };
                    let own = resolve::active_task_for(&rows, &caller, is_active);
                    // The renewal folder both picks the claim to renew and
                    // binds the renewal to it, so a folder that may not
                    // renew (a proxy `cwd`) cannot pick the claim either.
                    let renewer = resolve::Caller {
                        folder: renewal_folder.map(str::trim).filter(|w| !w.is_empty()),
                        ..caller
                    };
                    let renewed = if renewer.folder == caller.folder {
                        own
                    } else {
                        resolve::active_task_for(&rows, &renewer, is_active)
                    };
                    // A call whose renewal names no folder (a file lookup
                    // without `project_root`) also renews the session's own
                    // claim in the folder it runs in, bound to that folder.
                    let here = caller
                        .folder
                        .filter(|_| renewer.folder.is_none())
                        .and_then(|folder| own.filter(|r| resolve::in_folder(r, folder)))
                        .filter(|r| renewed.is_none_or(|n| n.id != r.id));
                    let renewals = renewed
                        .map(|r| (r, renewer.folder))
                        .into_iter()
                        .chain(here.map(|r| (r, caller.folder)));
                    for (row, folder) in renewals {
                        if resolve::renewal_due(row, &caller, now, claim::ReviveCall::Write) {
                            resolve::renew_seen_at_signing(
                                store,
                                &ns,
                                &row.id,
                                session_id,
                                now,
                                [folder, session_folder],
                                claim::ReviveCall::Write,
                            )
                            .await;
                        }
                    }
                    own.map(|r| r.id.clone())
                }
                None => worktree
                    .and_then(|w| pick(&|r| gate::task_in_worktree(r, w)))
                    .or_else(|| pick(&|_| true)),
            };
            if let Some(id) = attributed {
                fields.task_id = id;
            }
        }
    }

    // Resolve the ledger root: explicit caller root, then the namespace
    // registry/directory roots, then cwd walked up to a worktree marker.
    // Review fix round 2: this recorder writes ONLY the
    // versioned `events[]` receipt and the additive `tool_invocations`
    // counter. Legacy `queries[]` rows belong exclusively to the handler-
    // internal ledger recorders, so none are written here.
    let Some(root) = receipt_ledger_root(caller_root, store, &ns).await else {
        return;
    };
    let ledger_path = root.join(".NeuroStrata/session_queries.json");
    let tool = fields.tool.clone();
    tool_receipts::mutate_session_ledger(&ledger_path, &ns, |doc| {
        tool_receipts::append_event(doc, fields.to_value());
        tool_receipts::bump_tool_invocation(doc, &tool);
    });
}

/// [`record_tool_receipt_renewing_from`] with no session folder.
#[cfg(test)]
pub async fn record_tool_receipt_renewing_in(
    store: &Arc<dyn VectorStore>,
    fields: tool_receipts::ReceiptFields,
    caller_root: Option<&str>,
    renewal_folder: Option<&str>,
) {
    record_tool_receipt_renewing_from(store, fields, caller_root, renewal_folder, None).await;
}
