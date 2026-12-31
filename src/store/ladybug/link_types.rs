//! The memory types of the rows the link checks resolved, read by key in
//! the resolution's store turn, and the per-link reason for each target the
//! shape check cannot judge.

use super::explain_engine_error;
use super::failed_id_ref;
use super::linked_nodes;
use super::Connection;
use super::HashMap;
use super::LinkedNodes;

/// What the shape check knows about its link targets, keyed by the target
/// as written: the memory type of each one that resolved, and the reason for
/// each one it could not judge.
#[derive(Debug, Default)]
pub(super) struct LinkTargets {
    pub(super) types: HashMap<String, String>,
    pub(super) unread: HashMap<String, String>,
}

/// The memory type of each target that `resolutions` resolves. A missing or
/// ambiguous target has neither a type nor a reason. A failed resolution, or
/// a resolved row whose type cannot be read, is reported per target, so one
/// failure does not hide the rest of the report. The type read stops at the
/// first id that fails: that id carries its full error, and each id after it
/// gets a short reason naming the first declared target, in sort order, that
/// resolved to the failed id (cut to 128 bytes). Every link that declares the
/// failed id still shows its full error.
pub(super) fn resolved_link_types(
    conn: &Connection,
    resolutions: HashMap<&str, crate::traits::TargetResolution>,
) -> LinkTargets {
    resolved_link_types_with(conn, resolutions, linked_nodes)
}

/// An engine error's text with the advice `explain_engine_error` adds for a
/// full buffer pool, so the advice reaches the warning that reports it.
fn with_engine_advice(error: &str) -> String {
    format!("{:#}", explain_engine_error(anyhow::anyhow!("{error}")))
}

/// `resolved_link_types` with the type read as a seam.
pub(super) fn resolved_link_types_with(
    conn: &Connection,
    resolutions: HashMap<&str, crate::traits::TargetResolution>,
    read_types: impl FnOnce(&Connection, &std::collections::BTreeSet<String>) -> LinkedNodes,
) -> LinkTargets {
    let mut out = LinkTargets::default();
    let mut resolved: Vec<(&str, String)> = Vec::new();
    for (target, resolution) in resolutions {
        match resolution {
            crate::traits::TargetResolution::Resolved(stored) => resolved.push((target, stored)),
            crate::traits::TargetResolution::Failed(error) => {
                out.unread.insert(
                    target.to_string(),
                    format!(
                        "link target could not be resolved: {target}: {}",
                        with_engine_advice(&error)
                    ),
                );
            }
            _ => {}
        }
    }
    let stored: std::collections::BTreeSet<String> =
        resolved.iter().map(|(_, stored)| stored.clone()).collect();
    let (nodes, unread) = read_types(conn, &stored);
    // The type read stops at its first failure, so a row it did not return
    // after that may never have been read.
    // Later targets name the declared target that carries the full error,
    // which the reader can find, not the stored id it resolved to.
    let stopped = unread.keys().min().map(|failed| {
        resolved
            .iter()
            .filter(|(_, stored)| stored == failed)
            .map(|(target, _)| *target)
            .min()
            .unwrap_or(failed.as_str())
            .to_string()
    });
    for (target, stored) in resolved {
        let why = if let Some(node) = nodes.get(&stored) {
            match &node.memory_type {
                Ok(memory_type) => {
                    out.types.insert(target.to_string(), memory_type.clone());
                    continue;
                }
                Err(value) => format!(
                    "link target type could not be read: {target}: no string memory type: {value}"
                ),
            }
        } else if let Some(error) = unread.get(&stored) {
            format!(
                "link target type could not be read: {target}: {}",
                with_engine_advice(error)
            )
        } else if let Some(failed_id) = &stopped {
            format!(
                "link target type could not be read: {target}: type read stopped at {}",
                failed_id_ref(failed_id)
            )
        } else {
            continue;
        };
        out.unread.insert(target.to_string(), why);
    }
    out
}
