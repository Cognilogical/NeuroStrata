use serde_json::{json, Value};

/// The `ruling_nudge` reply field of `task_update`: a note that reads like a
/// decision is only in the task's history, which search never reads, so the
/// reply asks for it as a memory. The rules or facts the ruling changes come
/// from that save: add_memory's reply lists the nearest ones, and the nudge
/// says how to correct them (#1065). Null when the note does not read as a
/// ruling.
pub(super) fn ruling_nudge(task_id: &str, note: Option<&str>) -> Value {
    if !note.is_some_and(|n| !crate::task::intent::detect_ruling_signals(n).is_empty()) {
        return Value::Null;
    }
    json!(format!(
        "If this note records a decision, save it with neurostrata_add_memory (memory_type rule or fact, \
         in this namespace) so recall can find it; task notes are not searched. Write it so it reads on \
         its own, with its subject and reason. If it waits on work, set metadata.waits_on to that task's \
         id (this task: {task_id}). If the save is refused, or the reply says an existing memory was \
         reused, say so and stop. If the reply has no similar_memories list, or says the lookup of \
         nearest memories failed, say so and keep the saved memory; saving again will not bring the list \
         back. Otherwise read each row of that list once: supersede each rule or fact the ruling changes, \
         or that already says the same, with its whole corrected text, keeping what the ruling does not \
         change, and pass the ruling's reason as reason; if several rows say the same, supersede one and name the others in your reply. Rows that supersede replies list are not part of this ruling. Archive nothing \
         until all of those are done, whatever the replies suggest. Then archive the memory you saved \
         only if at least one supersede succeeded, none failed, and the superseded rows hold the whole ruling, and none of them expires (valid_to) unless the ruling does; otherwise keep it and say why. If the archive fails, say so."
    ))
}
