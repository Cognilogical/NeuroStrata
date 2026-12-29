use serde_json::{json, Value};

/// The `ruling_nudge` reply field of `task_update`: a note that reads like a
/// decision is only in the task's history, which search never reads, so the
/// reply asks for it as a memory. The rules or facts the ruling changes come
/// from that save: add_memory's reply lists the nearest ones, and the nudge
/// says how to correct them, keeping the saved ruling (#1065). Null when the note does not read as a
/// ruling.
pub(super) fn ruling_nudge(task_id: &str, note: Option<&str>) -> Value {
    if !note.is_some_and(|n| !crate::task::intent::detect_ruling_signals(n).is_empty()) {
        return Value::Null;
    }
    json!(format!(
        "If this note records a decision, save it with neurostrata_add_memory (memory_type rule or \
         fact, in this namespace) so recall can find it; task notes are not searched. Write it so it \
         reads on its own, with its subject and reason. If it waits on work, set metadata.waits_on to \
         that task's id (this task: {task_id}). If the save is refused, or the reply says an existing \
         memory was reused, an exact copy was found or a duplicate was detected, say so and stop. \
         Keep the memory you saved: \
         while you correct the rules the ruling changes, do not archive or supersede it, even where \
         the add_memory or supersede_memory reply or tool description says to. If the reply has no \
         similar_memories list, or says the lookup of nearest memories failed, say so and do not \
         save the ruling again. Otherwise read each row of that list once and supersede every rule \
         or fact the ruling changes, including stored duplicates of one it changes, with its whole \
         corrected text, keeping what the ruling does not change, and pass the ruling's reason as \
         reason. If a supersede fails, say which row and why."
    ))
}
