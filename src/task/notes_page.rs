//! The note history a task read returns, and its pages.
//!
//! A note's position in a task's history (`index`, 0 = the first slot) never
//! moves: entries are only appended, except that a new automatic handoff note
//! replaces, in its slot, the latest note that starts with "handoff ("
//! (`session_events::annotate_handoff`), so that slot keeps its index but its
//! text, and its `at`, can be newer than the notes after it. A read without paging arguments returns the latest
//! notes (and the latest handoff note whole when its index falls below
//! theirs); older notes are read a page at a time
//! with `notes_before` (by position) or `notes_query` (by text). A note is
//! never cut: a page stops before a note that would pass the page's
//! character budget, and a single note bigger than the budget is a page of
//! its own.

use serde_json::{Map, Value, json};

use super::session_events;

/// Notes a read carries without paging arguments or `include_history`: the
/// latest ones by index.
pub(crate) const TASK_RECENT_NOTES: usize = 5;

/// About how many characters of note text one page holds. A note is never
/// cut to fit: the page ends before it, or carries it alone.
pub(crate) const TASK_NOTES_PAGE_MAX_CHARS: usize = 20_000;

/// Notes a page holds when `notes_limit` is left out.
pub(crate) const TASK_NOTES_DEFAULT_LIMIT: usize = 5;

/// The largest `notes_limit` a caller may ask for.
pub(crate) const TASK_NOTES_MAX_LIMIT: usize = 20;

/// The paging arguments of a `neurostrata_task_get` call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NotesPaging {
    /// Only notes with an index below this one.
    pub before: Option<usize>,
    pub limit: usize,
    /// Lowercased by [`fold`]: only notes whose text contains it.
    pub query: Option<String>,
}

fn optional_index(args: &Value, key: &str) -> Result<Option<usize>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .map(Some)
            .ok_or_else(|| format!("ERROR: '{key}' must be a non-negative integer.")),
    }
}

/// The caller's paging arguments, `None` when it sent none. A paging argument
/// sent as null counts as left out, as task_get's other optional arguments
/// do. Refuses a bad value, and paging together with `include_history: true`
/// (which already returns every note).
pub(crate) fn parse_paging(
    args: &Value,
    include_history: bool,
) -> Result<Option<NotesPaging>, String> {
    let before = optional_index(args, "notes_before")?;
    let limit = match args.get("notes_limit") {
        None | Some(Value::Null) => None,
        Some(v) => match v.as_u64() {
            Some(n) if (1..=TASK_NOTES_MAX_LIMIT as u64).contains(&n) => Some(n as usize),
            _ => {
                return Err(format!(
                    "ERROR: 'notes_limit' must be an integer from 1 to {TASK_NOTES_MAX_LIMIT}."
                ));
            }
        },
    };
    let query = match args.get("notes_query") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if !s.trim().is_empty() => Some(fold(s)),
        Some(_) => return Err("ERROR: 'notes_query' must be a non-empty string.".to_string()),
    };
    if before.is_none() && limit.is_none() && query.is_none() {
        return Ok(None);
    }
    if include_history {
        return Err("ERROR: include_history: true returns every note; it cannot be combined with notes_before, notes_limit or notes_query.".to_string());
    }
    Ok(Some(NotesPaging {
        before,
        limit: limit.unwrap_or(TASK_NOTES_DEFAULT_LIMIT),
        query,
    }))
}

/// A copy of the note with its position in the history.
pub(crate) fn with_index(note: &Value, index: usize) -> Value {
    let mut note = note.clone();
    if let Some(obj) = note.as_object_mut() {
        obj.insert("index".to_string(), json!(index));
    }
    note
}

/// How `notes_query` compares text: each character lowercased on its own
/// (`char::to_lowercase`, so a word-final capital sigma lowers as any other),
/// then final sigma mapped to sigma. It is not full Unicode case folding:
/// `STRASSE` does not find `Straße`.
fn fold(text: &str) -> String {
    text.chars()
        .flat_map(char::to_lowercase)
        .map(|c| if c == '\u{03C2}' { '\u{03C3}' } else { c })
        .collect()
}

fn note_text(note: &Value) -> &str {
    note.get("note").and_then(Value::as_str).unwrap_or("")
}

fn note_chars(note: &Value) -> usize {
    note_text(note).chars().count()
}

/// Every note, each with its index: `include_history: true`.
pub(crate) fn all_notes(notes: &[Value]) -> Vec<Value> {
    notes
        .iter()
        .enumerate()
        .map(|(i, n)| with_index(n, i))
        .collect()
}

/// Puts the default read into `task`: the last [`TASK_RECENT_NOTES`] notes
/// by index as `history` (each with its index), `history_count`, and
/// `last_handoff` (whole, with its index) when the latest handoff note
/// (`session_events::handoff_entry`) falls in the cut below them. Being
/// replaced in place, that handoff may still be newer than the notes shown;
/// its `at` says. Returns the index of the oldest note shown, `None` when
/// there are none.
pub(crate) fn put_recent(task: &mut Map<String, Value>, notes: &[Value]) -> Option<usize> {
    let start = notes.len().saturating_sub(TASK_RECENT_NOTES);
    if start > 0 {
        let (cut, recent) = notes.split_at(start);
        // An older version kept the handoff in the history, where the cut
        // would hide it.
        let full = json!({ "history": notes });
        let handoff = session_events::handoff_entry(&full)
            .filter(|h| cut.contains(h) && !recent.contains(h))
            .and_then(|h| cut.iter().rposition(|n| n == h).map(|i| with_index(h, i)));
        if let Some(handoff) = handoff {
            task.insert("last_handoff".to_string(), handoff);
        }
    }
    let recent: Vec<Value> = notes[start..]
        .iter()
        .enumerate()
        .map(|(i, n)| with_index(n, start + i))
        .collect();
    task.insert("history".to_string(), json!(recent));
    task.insert("history_count".to_string(), json!(notes.len()));
    (start < notes.len()).then_some(start)
}

/// The one line a fresh claim adds when older notes than the ones it shows
/// exist.
pub(crate) fn older_notes_hint(older: usize, oldest_shown: usize) -> String {
    format!(
        "{older} older notes: read them with neurostrata_task_get, notes_before: {oldest_shown} (notes_limit 1-{TASK_NOTES_MAX_LIMIT} a page, default {TASK_NOTES_DEFAULT_LIMIT}), or notes_query: <text> to find one."
    )
}

/// Puts one page into `task`: `history` holds the page, oldest to newest,
/// each note with its index; `history_count` the whole history's length;
/// `next_before` the index to pass as `notes_before` for the next older page,
/// left out when no older candidate remains.
///
/// The candidates are the notes below `before` (every note when it is left
/// out) and, with a query, only those whose text contains it
/// (both sides lowered by [`fold`]). The page takes the newest candidates
/// first, up to `limit` notes and [`TASK_NOTES_PAGE_MAX_CHARS`] characters of note text;
/// it stops before a note that would pass the budget, except that the first
/// note always goes in whole, however big.
pub(crate) fn put_page(task: &mut Map<String, Value>, notes: &[Value], paging: &NotesPaging) {
    let bound = paging.before.unwrap_or(notes.len()).min(notes.len());
    let candidates = (0..bound).rev().filter(|&i| {
        paging
            .query
            .as_deref()
            .is_none_or(|q| fold(note_text(&notes[i])).contains(q))
    });
    let mut picked: Vec<usize> = Vec::new();
    let mut chars = 0usize;
    let mut more = false;
    for i in candidates {
        let size = note_chars(&notes[i]);
        if picked.len() == paging.limit
            || (!picked.is_empty() && chars + size > TASK_NOTES_PAGE_MAX_CHARS)
        {
            more = true;
            break;
        }
        chars += size;
        picked.push(i);
    }
    picked.reverse();
    let page: Vec<Value> = picked.iter().map(|&i| with_index(&notes[i], i)).collect();
    task.insert("history".to_string(), json!(page));
    task.insert("history_count".to_string(), json!(notes.len()));
    if more {
        if let Some(&oldest) = picked.first() {
            task.insert("next_before".to_string(), json!(oldest));
        }
    }
}
