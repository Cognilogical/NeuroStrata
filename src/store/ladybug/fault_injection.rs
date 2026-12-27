use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    /// `PublicationJournal::rollback` cannot restore its recorded changes.
    JournalRollback,
    /// Only the bare-row half of a journal rollback fails; alias restores
    /// still run. Models a heterogeneous partial rollback (#M1).
    JournalBareRowRollback,
    /// The atomic `rolled_back` + pointer-restore commit fails.
    AtomicRollbackCommit,
    /// Clearing the publication marker after a successful rollback fails.
    MarkerClearAfterRollback,
    /// The publication reconciliation step fails (a transient engine error
    /// after the pointer flip, before the staging row is cleared).
    PublicationReconcile,
    /// The pre-MERGE old-alias snapshot read fails.
    AliasSnapshotRead,
    /// `abort_generation` cannot restore the generation pointer.
    AbortPointerRestore,
    /// A staging marker appears after the pre-turn alias resolution but
    /// before the writer turn (models a racing `begin_generation`).
    StagingMarkerAfterAliasMatch,
    /// `abort_generation` cannot record the allocation high-water mark.
    AbortCounterRecord,
    /// `migrate_null_namespaces` fails, so the open must not record aliases.
    NullNamespaceRecovery,
    /// The alias leg fails after recording its first alias, leaving a real
    /// but incomplete `LegacyIdAlias` table behind (`#17`).
    AliasRecordingAfterFirstInsert,
    /// Staged alias-ledger initialization fails after the scratch table is
    /// created but before its ownership sentinel row is committed (`#16`).
    AliasLedgerInitBeforeSentinel,
    /// Staged alias-ledger initialization fails after the sentinel row is
    /// committed but before the publish rename (`#16`).
    AliasLedgerPublishRename,
    /// `migrate_null_namespaces` fails right after its first row mutation,
    /// leaving the durable eligibility ledger `in_progress` beside a
    /// half-recovered store (PR #485 review, `PRRT_kwDOSGVZFM69QU8y`).
    NamespaceRecoveryAfterFirstRowMutation,
    /// `migrate_null_namespaces` fails after its final row mutation but
    /// before it settles the ledger `complete`, stranding `in_progress`
    /// beside a fully recovered store (PR #485 review,
    /// `PRRT_kwDOSGVZFM69QU9h`).
    NamespaceRecoveryBeforeComplete,
    /// The primary-key rebuild fails after its renames, inside the swap, so
    /// only `RenameLog::rollback` can put the original tables back.
    RebuildAfterSwap,
    /// The rebuild ledger's existence probe fails with a real error.
    RebuildLedgerProbe,
    /// An incident edge table's `table_info` probe fails while reading the
    /// evidence used to recover a NULL namespace (`#4`).
    EdgeTableInfoProbe,
    /// The managed ontology projection drop fails after the delete it
    /// accompanies, so only the caller's transaction can restore both.
    OntologyProjectionDrop,
    /// The managed ontology projection sync fails after a relocate has
    /// dropped the source and added the destination projection.
    OntologyProjectionSync,
}

type Plan = Arc<Mutex<Vec<Fault>>>;

fn plans() -> &'static Mutex<HashMap<usize, Plan>> {
    static PLANS: OnceLock<Mutex<HashMap<usize, Plan>>> = OnceLock::new();
    PLANS.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn arm(key: usize, faults: &[Fault]) {
    plans()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(key, Arc::new(Mutex::new(faults.to_vec())));
}

pub fn disarm(key: usize) {
    plans()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remove(&key);
}

thread_local! {
    /// The plan bound to this thread while it runs one store's engine work.
    static CURRENT: RefCell<Option<Plan>> = const { RefCell::new(None) };
}

/// Binds the current thread to `key`'s plan until it drops, restoring the
/// previous binding (nested engine work on one thread).
pub struct Bound(Option<Plan>);

impl Drop for Bound {
    fn drop(&mut self) {
        CURRENT.with(|current| *current.borrow_mut() = self.0.take());
    }
}

pub fn bind(key: usize) -> Bound {
    let plan = plans()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(&key)
        .cloned();
    let previous = CURRENT.with(|current| current.replace(plan));
    Bound(previous)
}

pub fn armed(fault: Fault) -> bool {
    CURRENT.with(|current| {
        current
            .borrow()
            .as_ref()
            .map(|plan| {
                plan.lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .contains(&fault)
            })
            .unwrap_or(false)
    })
}
