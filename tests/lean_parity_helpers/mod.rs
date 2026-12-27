use super::*;

/// Compact witness tuple for the short CERT_CHAIN fail-closed cases.
pub(crate) type ShortCertChainCase<'a> = (usize, &'a [bool], &'a [bool], &'a [bool], bool);

/// The statuses in the exact order used by `proofs/Main.lean`.
pub(crate) const TASK_STATUSES: [formal_kernel::KernelTaskStatus; 4] = [
    formal_kernel::KernelTaskStatus::Open,
    formal_kernel::KernelTaskStatus::InProgress,
    formal_kernel::KernelTaskStatus::Blocked,
    formal_kernel::KernelTaskStatus::Done,
];

/// The lifecycle states in the exact order used by `proofs/Main.lean`.
pub(crate) const LIFECYCLE_STATES: [formal_kernel::KernelLifecycleState; 4] = [
    formal_kernel::KernelLifecycleState::Active,
    formal_kernel::KernelLifecycleState::Archived,
    formal_kernel::KernelLifecycleState::Superseded,
    formal_kernel::KernelLifecycleState::Tombstoned,
];

pub(crate) fn bool_str(b: bool) -> &'static str {
    if b {
        "true"
    } else {
        "false"
    }
}

pub(crate) fn connector_post_verdict_tag(v: KernelConnectorPostVerdict) -> &'static str {
    match v {
        KernelConnectorPostVerdict::AllowPostOutput => "allow_post_output",
        KernelConnectorPostVerdict::DenyObservedBoundsExceeded => "deny_observed_bounds_exceeded",
        KernelConnectorPostVerdict::DenySourceDigestMismatch => "deny_source_digest_mismatch",
        KernelConnectorPostVerdict::DenyCasConflict => "deny_cas_conflict",
    }
}

pub(crate) fn working_set_tier_tag(tier: formal_kernel::WorkingSetTier) -> &'static str {
    match tier {
        formal_kernel::WorkingSetTier::Immortal => "Immortal",
        formal_kernel::WorkingSetTier::PinnedRoot => "PinnedRoot",
        formal_kernel::WorkingSetTier::YoungGen => "YoungGen",
        formal_kernel::WorkingSetTier::EvictedStub => "EvictedStub",
    }
}

pub(crate) fn working_set_action_tag(action: formal_kernel::GcAction) -> &'static str {
    match action {
        formal_kernel::GcAction::RetainFull => "retain_full",
        formal_kernel::GcAction::PromoteToYoungGen => "promote_to_young_gen",
        formal_kernel::GcAction::DemoteToStub => "demote_to_stub",
        formal_kernel::GcAction::RetainStub => "retain_stub",
    }
}

/// Fixed-size 64-element bool array with the given prefix set, rest `false`.
pub(crate) fn bool_array_64(prefix: &[bool]) -> [bool; 64] {
    let mut arr = [false; 64];
    for (i, &b) in prefix.iter().enumerate() {
        arr[i] = b;
    }
    arr
}

/// Render a `[bool; 64]` exactly like Lean prints its `List Bool` literal:
/// `[true,true,false,...]` (no spaces after commas), matching the hardcoded
/// `CERT_CHAIN` rows in `proofs/Main.lean`.
pub(crate) fn bool_array_str(b: &[bool; 64]) -> String {
    let parts: Vec<String> = b
        .iter()
        .map(|x| {
            if *x {
                "true".to_string()
            } else {
                "false".to_string()
            }
        })
        .collect();
    format!("[{}]", parts.join(","))
}

/// Render a bool slice exactly like Lean prints a `List Bool` literal.
pub(crate) fn bool_slice_str(b: &[bool]) -> String {
    let parts: Vec<String> = b
        .iter()
        .map(|x| {
            if *x {
                "true".to_string()
            } else {
                "false".to_string()
            }
        })
        .collect();
    format!("[{}]", parts.join(","))
}

/// Render certificate step witnesses as `tag:pc:avail,...`.
pub(crate) fn cert_steps_str(steps: &[KernelCertificateStep]) -> String {
    let parts: Vec<String> = steps
        .iter()
        .map(|s| {
            format!(
                "{}:{}:{}",
                s.rule_tag, s.premise_count, s.premises_available
            )
        })
        .collect();
    format!("[{}]", parts.join(","))
}
pub(crate) fn repo_root() -> PathBuf {
    // CARGO_MANIFEST_DIR points at the crate root that owns this test target.
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}
