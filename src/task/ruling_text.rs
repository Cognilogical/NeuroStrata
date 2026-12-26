use super::{RulingRelated, RULING_RULE_PREVIEW_CHARS};
use serde_json::{json, Value};

/// Whether `c` is an invisible format character (Unicode `Cf`) that can
/// reorder or hide the text around it. Rust has no `is_format`, so the ranges
/// that matter for spoofing are listed: soft hyphen, bidi controls, zero-width
/// characters, word joiner, BOM, interlinear annotations and tag characters.
fn is_format_char(c: char) -> bool {
    matches!(c,
        '\u{00AD}' | '\u{061C}' | '\u{070F}' | '\u{180E}'
        | '\u{200B}'..='\u{200F}'
        | '\u{202A}'..='\u{202E}'
        | '\u{2060}'..='\u{2064}'
        | '\u{2066}'..='\u{2069}'
        | '\u{FEFF}'
        | '\u{FFF9}'..='\u{FFFB}'
        | '\u{110BD}' | '\u{110CD}'
        | '\u{1BCA0}'..='\u{1BCA3}'
        | '\u{1D173}'..='\u{1D17A}'
        | '\u{E0001}' | '\u{E0020}'..='\u{E007F}'
    )
}

/// The longest memory id the ruling nudge prints: ids are store data too, and
/// an unbounded one could push the nudge past its line.
pub(super) const RULING_ID_MAX_CHARS: usize = 128;

/// Untrusted store text as inert single-line data: control and format
/// (bidi/zero-width) characters are blanked, parentheses become brackets, and
/// the result is capped at `max` characters (an ellipsis marks a cut). `{:?}`
/// at the call site then quotes and escapes what remains, so a quote or
/// backslash cannot leave the data region.
fn ruling_inert(text: &str, max: usize) -> String {
    let mut out: String = text
        .chars()
        .map(|c| {
            // Cc/Cf/Zl/Zp and bidi/zero-width/tag controls can spoof or
            // restructure the instruction prose (F0439/F0440). Reuse the
            // shared Unicode format/directional coverage so omitted Cf ranges
            // (e.g. U+0600-0605, U+06DD, U+13430-1343F) are filtered too.
            let unsafe_preview = c.is_control()
                || is_format_char(c)
                || crate::root_marker::is_format_or_directional(c)
                || matches!(
                    c,
                    '\u{034F}'
                        | '\u{115F}'
                        | '\u{1160}'
                        | '\u{17B4}'
                        | '\u{17B5}'
                        | '\u{3164}'
                        | '\u{FE00}'..='\u{FE0F}'
                        | '\u{FFA0}'
                        | '\u{FFF0}'..='\u{FFF8}'
                        | '\u{E0000}'..='\u{E0FFF}'
                );
            if unsafe_preview {
                ' '
            } else {
                match c {
                    '(' => '[',
                    ')' => ']',
                    other => other,
                }
            }
        })
        .take(max)
        .collect();
    if text.chars().count() > max {
        out.push_str("...");
    }
    out
}

/// One named memory for the nudge: the type, the id as a quoted token, and the
/// stored text as an escaped preview inside a labeled data region. Both the id
/// and the text are store data and go through [`ruling_inert`] (F0450).
pub(super) fn ruling_preview(r: &RulingRelated) -> String {
    if r.id_only {
        return format!(
            "{} {:?} (a Golden Rule; read it whole with neurostrata_get_memory)",
            r.memory_type,
            ruling_inert(&r.id, RULING_ID_MAX_CHARS)
        );
    }
    let text_max = if r.whole {
        usize::MAX
    } else {
        RULING_RULE_PREVIEW_CHARS
    };
    format!(
        "{} {:?} (stored text: {:?})",
        r.memory_type,
        ruling_inert(&r.id, RULING_ID_MAX_CHARS),
        ruling_inert(&r.content, text_max)
    )
}

/// The `ruling_nudge` reply field of `task_update`: a note that reads like a
/// decision is only in the task's history, which search never reads, so the
/// reply asks for it as a memory. It also names the stored rules or facts the
/// ruling may change (`related`, from [`ruling_candidates`]). Null when the
/// note is not a ruling (`related` is `None`).
pub(super) fn ruling_nudge(
    task_id: &str,
    note: Option<&str>,
    related: Option<&[RulingRelated]>,
) -> Value {
    let Some(related) = related else {
        return Value::Null;
    };
    let mut nudge = format!(
        "If this note records a decision, save it with neurostrata_add_memory (memory_type rule or fact, \
         in this namespace) so recall can find it; task notes are not searched. If it waits on work, set metadata.waits_on to that \
         task's id (this task: {task_id}); completing that task then lists it."
    );
    if !related.is_empty() {
        let named: Vec<String> = related.iter().map(ruling_preview).collect();
        // Cite an owner only when the ruling clause names one (F0443): an
        // owner named in a different clause must not attribute this ruling.
        let reason = if note.is_some_and(crate::task::intent::names_an_owner_for_ruling) {
            "the owner's reason"
        } else {
            "the reason"
        };
        let label = if related.len() == 1 {
            "affected memory"
        } else {
            "affected memories"
        };
        nudge.push_str(&format!(
            " This may change one or more of: {}. If so, supersede the {label} with the exception and {reason}; \
             otherwise save the ruling as a new rule or fact with the reason.",
            named.join(", or ")
        ));
    }
    json!(nudge)
}
