//! Deterministic lexical task-intent detector (Mechanism 2).
//!
//! Zero-latency, 100% deterministic. Scans text for high-signal task phrases
//! and emits an advisory `TaskIntentSignal` per distinct marker matched. Never
//! blocks the caller; the nudge is advisory only.

use serde::Serialize;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TaskIntentSignal {
    pub marker: &'static str,
    pub excerpt: String,
    /// Byte span of the matched excerpt in the scanned text.
    pub start: usize,
    pub end: usize,
}

/// Closed table of high-signal task phrases (lowercase). Order is the
/// emission order.
// (match_str, canonical_marker). match_str may carry a trailing space for
// word-boundary safety; canonical_marker is what gets emitted (trimmed).
const MARKERS: &[(&str, &str)] = &[
    ("todo:", "todo:"),
    ("fixme:", "fixme:"),
    ("follow-up:", "follow-up:"),
    ("followup:", "followup:"),
    ("next step:", "next step:"),
    ("action item:", "action item:"),
    ("remaining work:", "remaining work:"),
    ("we should also ", "we should also"),
    ("later we need to ", "later we need to"),
    ("need to follow up", "need to follow up"),
    ("still need to ", "still need to"),
    ("must also fix ", "must also fix"),
    ("filed follow-up", "filed follow-up"),
    ("defer ", "defer"),
    ("deferred ", "deferred"),
];

const NEGATION_PREFIXES: &[&str] = &["never ", "do not ", "don't ", "do not, "];

/// Largest byte offset `i <= max_bytes.min(s.len())` such that
/// `s.is_char_boundary(i)` — never slices a multi-byte UTF-8 codepoint.
fn safe_prefix(s: &str, max_bytes: usize) -> &str {
    let mut end = max_bytes.min(s.len());
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Case-insensitive substring search using ASCII case folding only, so the
/// returned byte offset is always a char boundary of the ORIGINAL haystack
/// (no `to_lowercase()` re-encoding that can shift byte offsets under
/// multi-byte characters like "→", "İ", or emoji). All markers are ASCII,
/// so ASCII folding matches everything a Unicode fold would for them.
fn find_ascii_ci(haystack: &str, needle: &str) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    let hb = haystack.as_bytes();
    let nb = needle.as_bytes();
    for start in 0..=hb.len().saturating_sub(nb.len()) {
        if !haystack.is_char_boundary(start) {
            continue;
        }
        if (0..nb.len()).all(|j| hb[start + j].eq_ignore_ascii_case(&nb[j])) {
            return Some(start);
        }
    }
    None
}

/// Detect task-shaped statements in `text`. Case-insensitive substring match
/// on clause boundaries. Returns one signal per distinct marker matched (in
/// table order), with the trimmed clause (capped at 160 chars) as `excerpt`.
pub fn detect_task_intents(text: &str) -> Vec<TaskIntentSignal> {
    let mut out: Vec<TaskIntentSignal> = Vec::new();
    let mut seen: std::collections::HashSet<&str> = std::collections::HashSet::new();

    for &(match_str, canonical) in MARKERS {
        // find first occurrence (case-insensitive, char-boundary aligned) of
        // match_str directly in the original text
        let idx = match find_ascii_ci(text, match_str) {
            Some(i) => i,
            None => continue,
        };
        if seen.contains(canonical) {
            continue;
        }
        // negation guard: skip if the clause containing the marker starts with
        // a negation prefix (normative "never"/"do not" rule statements).
        let clause_start = text[..idx].rfind('\n').map(|p| p + 1).unwrap_or(0);
        // also consider sentence boundary ". "
        let mut start = clause_start;
        if let Some(pos) = text[..idx].rfind(". ") {
            if pos + 2 > start {
                start = pos + 2;
            }
        }
        let clause_prefix = text[start..idx].trim_start().to_lowercase();
        let negated = NEGATION_PREFIXES
            .iter()
            .any(|p| clause_prefix.starts_with(p));
        if negated {
            continue;
        }

        seen.insert(canonical);
        let (excerpt, end) = excerpt_at(text, idx);
        out.push(TaskIntentSignal {
            marker: canonical,
            excerpt,
            start: idx,
            end,
        });
    }
    // stable order = MARKERS order (already iterated in order)
    out
}

/// From the marker at `idx` to the end of its line, capped at 160 chars.
fn excerpt_at(text: &str, idx: usize) -> (String, usize) {
    let rest = &text[idx..];
    let end = rest.find('\n').unwrap_or(rest.len()).min(160);
    let mut excerpt: String = safe_prefix(rest, end).trim_end().to_string();
    if excerpt.chars().count() > 160 {
        excerpt = excerpt.chars().take(160).collect();
    }
    let end = idx + excerpt.len();
    (excerpt, end)
}

/// Phrases that record an owner's decision (lowercase). Order is the
/// emission order.
const RULING_MARKERS: &[&str] = &[
    "decided",
    "out of scope",
    "reply only",
    "won't fix",
    "filed #",
    "owner ok",
    "owner:",
    "deferred until",
    "owner said",
    "owner ruled",
    "owner wants",
    "don't bother",
    "dont bother",
    "skip the",
    "no need to",
];

/// Markers that read as a ruling only when an action verb follows
/// ("no need to rerun", not "no need to worry").
const RULING_MARKERS_NEEDING_ACTION: &[&str] = &["no need to"];

/// Markers that attribute a ruling to an owner, as opposed to markers that
/// record a decision without saying who made it ("decided", "out of scope",
/// "won't fix") or only the absence of work ("skip the", "don't bother"). The
/// ruling nudge cites an owner only when one is actually named (#712 P2-1).
const RULING_OWNER_MARKERS: &[&str] = &[
    "owner ok",
    "owner:",
    "owner said",
    "owner ruled",
    "owner wants",
];

#[cfg(test)]
/// Whether `marker` occurs in `text` as a standalone phrase: the character
/// before it is not a word character (so "homeowner:" does not name an owner)
/// and neither is the character after it (so "owner:less" does not either,
/// P3-1).
fn contains_marker_phrase(text: &str, marker: &str) -> bool {
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    let mut from = 0;
    while let Some(idx) = find_ascii_ci(&text[from..], marker) {
        let start = from + idx;
        let end = start + marker.len();
        let before_ok = !text[..start].chars().next_back().is_some_and(is_word);
        let after_ok = !text[end..].chars().next().is_some_and(is_word);
        if before_ok && after_ok {
            return true;
        }
        from = end;
    }
    false
}

#[cfg(test)]
/// Whether the text attributes its ruling to an owner. Only phrases naming an
/// owner are recognized: a ruling attributed to a person by name ("Alice
/// ruled...") is a known false negative, not an owner citation (P3-15).
pub fn names_an_owner(text: &str) -> bool {
    let text = plain_apostrophes(text);
    RULING_OWNER_MARKERS
        .iter()
        .any(|marker| contains_marker_phrase(&text, marker))
}

/// Whether the ruling clause (the clause carrying a ruling marker) attributes
/// the ruling to an owner (F0443). Scans only marker-bearing clauses so an
/// owner named elsewhere in the note does not attribute an unrelated ruling.
pub fn names_an_owner_for_ruling(text: &str) -> bool {
    let text = &plain_apostrophes(text);
    // Owner phrases and clause ends are found once, and each marker's pass
    // walks the clause ends forward once, so the work is linear in the note
    // instead of a rescan of every clause (#1057).
    // Owner phrase spans in start order. Each marker's spans come sorted, so
    // merging the few lists keeps this linear, with memory per phrase rather
    // than per byte of the note.
    let lists: Vec<Vec<(usize, usize)>> = RULING_OWNER_MARKERS
        .iter()
        .map(|marker| marker_phrase_spans(text, marker).collect())
        .collect();
    let mut heads = vec![0usize; lists.len()];
    let mut owners: Vec<(usize, usize)> = Vec::new();
    while let Some(i) = (0..lists.len())
        .filter(|&i| heads[i] < lists[i].len())
        .min_by_key(|&i| lists[i][heads[i]].0)
    {
        owners.push(lists[i][heads[i]]);
        heads[i] += 1;
    }
    // earliest_end[i] is the smallest end among owners[i..].
    let mut earliest_end = vec![usize::MAX; owners.len() + 1];
    for i in (0..owners.len()).rev() {
        earliest_end[i] = earliest_end[i + 1].min(owners[i].1);
    }
    let clause_ends: Vec<usize> = text
        .match_indices(['.', '!', '?', '\n'])
        .map(|(i, _)| i + 1)
        .collect();
    for &marker in RULING_MARKERS {
        let mut scan = RulingClauseScan::new(text);
        // Index of the first clause end after the current marker; markers
        // come in increasing order, so it only moves forward.
        let mut next_end = 0;
        // Index of the first owner phrase starting at or after the clause
        // start, which also only moves forward within a pass.
        let mut next_owner = 0;
        let mut from = 0;
        while let Some(rel) = find_ascii_ci(&text[from..], marker) {
            let idx = from + rel;
            from = idx + 1;
            let end = idx + marker.len();
            let mid_word = text[..idx]
                .chars()
                .next_back()
                .is_some_and(char::is_alphanumeric)
                || (marker.ends_with(|c: char| c.is_ascii_alphanumeric())
                    && text[end..]
                        .chars()
                        .next()
                        .is_some_and(char::is_alphanumeric));
            if mid_word {
                continue;
            }
            if RULING_MARKERS_NEEDING_ACTION.contains(&marker)
                && !starts_with_action_verb(&text[end..])
            {
                continue;
            }
            let (clause_start, negated) = scan.clause_at(idx);
            if negated {
                continue;
            }
            // The clause runs to just past the first sentence or line end at
            // or after the marker's end.
            while clause_ends.get(next_end).is_some_and(|&e| e <= end) {
                next_end += 1;
            }
            let clause_end = clause_ends.get(next_end).copied().unwrap_or(text.len());
            // An owner phrase lies wholly in the clause. A clause starts after
            // whitespace and ends after punctuation, so a phrase there is
            // whole in the clause exactly when it is whole in the note.
            while owners
                .get(next_owner)
                .is_some_and(|&(s, _)| s < clause_start)
            {
                next_owner += 1;
            }
            if earliest_end[next_owner] <= clause_end {
                return true;
            }
        }
    }
    false
}

/// Every place `marker` occurs in `text` as a standalone phrase, as
/// the owner-phrase rules judge one (a non-word character on each side), as
/// (start, end) byte offsets.
fn marker_phrase_spans<'a>(
    text: &'a str,
    marker: &'a str,
) -> impl Iterator<Item = (usize, usize)> + 'a {
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    let mut from = 0;
    std::iter::from_fn(move || {
        while let Some(rel) = find_ascii_ci(&text[from..], marker) {
            let start = from + rel;
            // Markers start with an ASCII byte, so start + 1 is a char boundary.
            from = start + 1;
            let end = start + marker.len();
            let before_ok = !text[..start].chars().next_back().is_some_and(is_word);
            let after_ok = !text[end..].chars().next().is_some_and(is_word);
            if before_ok && after_ok {
                return Some((start, end));
            }
        }
        None
    })
}

/// The verbs that make a [`RULING_MARKERS_NEEDING_ACTION`] marker a ruling.
const RULING_ACTION_VERBS: &[&str] = &[
    "wait", "rerun", "run", "re-run", "fix", "update", "check", "build", "test", "push", "rebuild",
    "re-build", "recheck", "re-check", "retry", "revert", "remove", "delete", "merge", "deploy",
    "review",
];

/// Whether the first word or first two words of `rest` start with one of
/// [`RULING_ACTION_VERBS`] (e.g. "rebuild it", "re run it").
fn starts_with_action_verb(rest: &str) -> bool {
    let mut words = rest
        .split_whitespace()
        .map(|w| {
            w.chars()
                .take_while(|c| c.is_alphanumeric() || *c == '-')
                .collect::<String>()
                .to_lowercase()
        })
        .filter(|w| !w.is_empty());
    let first = match words.next() {
        Some(w) => w,
        None => return false,
    };
    if RULING_ACTION_VERBS.contains(&first.as_str()) {
        return true;
    }
    let second = match words.next() {
        Some(w) => w,
        None => return false,
    };
    let joined = format!("{first}-{second}");
    RULING_ACTION_VERBS.contains(&joined.as_str())
}

/// Words that, between the clause start and a ruling marker, make it the
/// absence of a decision ("we never decided", "not yet decided"). Covers
/// what `NEGATION_PREFIXES` covers, anywhere in the clause rather than only
/// at its start.
const RULING_NEGATIONS: &[&str] = &[
    "never",
    "not",
    "no",
    "don't",
    "didn't",
    "hasn't",
    "haven't",
    "isn't",
    "wasn't",
    "nothing",
    "can't",
    "cannot",
    "couldn't",
    "won't",
    "wouldn't",
    "shouldn't",
];

/// The boundaries a ruling clause starts after: a line, sentence, comma,
/// semicolon, colon or dash boundary. Each ends in whitespace, so a clause
/// always starts at a word boundary.
const RULING_CLAUSE_SEPARATORS: &[&str] = &[
    "\n",
    ". ",
    "? ",
    "! ",
    ", ",
    "; ",
    ": ",
    " - ",
    " \u{2014} ",
];

/// Whether `word` is one of [`RULING_NEGATIONS`]. They are ASCII and none
/// contains `k`, the only ASCII letter a non-ASCII character (the Kelvin
/// sign) lowercases to alone, so an ASCII case-insensitive match is the same
/// as lowercasing the word first.
fn is_ruling_negation(word: &str) -> bool {
    RULING_NEGATIONS
        .iter()
        .any(|n| word.eq_ignore_ascii_case(n))
}

/// Reads a note once, front to back, and answers for each marker offset
/// asked about (in increasing order) where its clause starts and whether a
/// negation word stands in the clause before it (#1057). Rescanning the
/// clause for every marker took quadratic time on a note full of markers.
struct RulingClauseScan<'a> {
    text: &'a str,
    /// Bytes before `pos` have been read.
    pos: usize,
    clause_start: usize,
    /// Start of the latest whole word read that is a negation.
    last_negation_start: Option<usize>,
    /// The word being read (a run of non-whitespace): where it starts, its
    /// first letter, digit or apostrophe, and the end of its last one, which
    /// bound the word once surrounding punctuation is trimmed.
    word_start: Option<usize>,
    word_first_kept: Option<usize>,
    word_kept_end: usize,
}

impl<'a> RulingClauseScan<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            text,
            pos: 0,
            clause_start: 0,
            last_negation_start: None,
            word_start: None,
            word_first_kept: None,
            word_kept_end: 0,
        }
    }

    /// The trimmed text of the word being read, if it has any.
    fn trimmed_word(&self) -> Option<&'a str> {
        self.word_first_kept
            .map(|first| &self.text[first..self.word_kept_end])
    }

    /// Reads up to byte `idx`, a char boundary not before the last one asked.
    fn read_to(&mut self, idx: usize) {
        debug_assert!(idx >= self.pos, "RulingClauseScan reads forward only");
        while self.pos < idx {
            let at = self.pos;
            let c = self.text[at..]
                .chars()
                .next()
                .expect("pos is inside the text");
            self.pos += c.len_utf8();
            if c.is_whitespace() {
                if let Some(start) = self.word_start.take() {
                    if self.trimmed_word().is_some_and(is_ruling_negation) {
                        self.last_negation_start = Some(start);
                    }
                }
                self.word_first_kept = None;
            } else {
                self.word_start.get_or_insert(at);
                if c.is_alphanumeric() || c == '\'' {
                    self.word_first_kept.get_or_insert(at);
                    self.word_kept_end = self.pos;
                }
            }
            let read = &self.text[..self.pos];
            if RULING_CLAUSE_SEPARATORS
                .iter()
                .any(|sep| read.ends_with(sep))
            {
                self.clause_start = self.pos;
            }
        }
    }

    /// Where the clause of a marker at `idx` starts, and whether a negation
    /// word stands between that start and `idx`. A word cut off by the
    /// marker counts as the part before it, as a split of the clause would.
    fn clause_at(&mut self, idx: usize) -> (usize, bool) {
        self.read_to(idx);
        let start = self.clause_start;
        let whole = self.last_negation_start.is_some_and(|s| s >= start);
        let cut = self.word_start.is_some_and(|s| s >= start)
            && self.trimmed_word().is_some_and(is_ruling_negation);
        (start, whole || cut)
    }
}

/// `text` with every apostrophe form written as ASCII `'`: text pasted from
/// chat, GitHub or a word processor writes "haven't" with a typographic,
/// modifier-letter or full-width apostrophe, and markers are ASCII.
fn plain_apostrophe(c: char) -> char {
    match c {
        '\u{2018}' | '\u{2019}' | '\u{201B}' | '\u{02BC}' | '\u{FF07}' => '\'',
        c => c,
    }
}

fn plain_apostrophes(text: &str) -> String {
    text.chars().map(plain_apostrophe).collect()
}

/// Normalized text plus, for each normalized byte offset at a char boundary,
/// the matching byte offset in the original `text`. Normalization only
/// replaces a multi-byte apostrophe with one ASCII byte, so the offsets shift
/// and callers that slice the original note must translate through this map.
fn plain_apostrophes_with_map(text: &str) -> (String, Vec<usize>) {
    let mut normalized = String::with_capacity(text.len());
    let mut map = Vec::with_capacity(text.len() + 1);
    for (orig_off, c) in text.char_indices() {
        let plain = plain_apostrophe(c);
        for _ in 0..plain.len_utf8() {
            map.push(orig_off);
        }
        normalized.push(plain);
    }
    map.push(text.len());
    (normalized, map)
}

/// Detect a recorded decision in `text`: the same scan as
/// [`detect_task_intents`], over [`RULING_MARKERS`]. A marker counts only
/// as whole words ("undecided" and "decidedly" are not "decided") and only
/// when no negation word stands before it in its clause; a negated mention
/// does not hide a later one. Every apostrophe form reads as `'`.
pub fn detect_ruling_signals(text: &str) -> Vec<TaskIntentSignal> {
    let (plain, map) = plain_apostrophes_with_map(text);
    let plain = plain.as_str();
    let mut out = Vec::new();
    for &marker in RULING_MARKERS {
        let mut scan = RulingClauseScan::new(plain);
        let mut from = 0;
        while let Some(rel) = find_ascii_ci(&plain[from..], marker) {
            let idx = from + rel;
            // Markers start with an ASCII byte, so idx + 1 is a char boundary.
            from = idx + 1;
            let end = idx + marker.len();
            let mid_word = plain[..idx]
                .chars()
                .next_back()
                .is_some_and(char::is_alphanumeric)
                || (marker.ends_with(|c: char| c.is_ascii_alphanumeric())
                    && plain[end..]
                        .chars()
                        .next()
                        .is_some_and(char::is_alphanumeric));
            if mid_word {
                continue;
            }
            if RULING_MARKERS_NEEDING_ACTION.contains(&marker)
                && !starts_with_action_verb(&plain[end..])
            {
                continue;
            }
            if scan.clause_at(idx).1 {
                continue;
            }
            let (_, excerpt_end) = excerpt_at(plain, idx);
            let orig_start = map[idx];
            let orig_end = map[excerpt_end];
            out.push(TaskIntentSignal {
                marker,
                excerpt: text[orig_start..orig_end].to_string(),
                start: orig_start,
                end: orig_end,
            });
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_gated_marker_is_in_the_full_list() {
        for marker in RULING_MARKERS_NEEDING_ACTION {
            assert!(
                RULING_MARKERS.contains(marker),
                "gated marker {marker:?} missing from RULING_MARKERS"
            );
        }
    }

    #[test]
    fn owner_markers_are_attributed_but_skip_markers_are_not() {
        assert!(names_an_owner("Owner: skip the rerun"));
        assert!(!names_an_owner("skip the rerun"));
        assert!(!names_an_owner("don't bother"));
    }

    /// P3-1/P3-6: every owner marker is itself a ruling marker, each one
    /// attributes a ruling, and a marker embedded in a longer word does not.
    #[test]
    fn owner_markers_match_whole_phrases_only() {
        for marker in RULING_OWNER_MARKERS {
            assert!(
                RULING_MARKERS.contains(marker),
                "owner marker {marker:?} missing from RULING_MARKERS"
            );
            assert!(names_an_owner(&format!("{marker} it")), "{marker}");
        }
        assert!(names_an_owner("Owner: skip the rerun"));
        assert!(!names_an_owner("homeowner: skip the rerun"));
        assert!(!names_an_owner("the owner:less build"));
        // An underscore joins words, so "x_owner ok" names no owner (#1057).
        assert!(!names_an_owner_for_ruling("decided, x_owner ok"));
        assert!(names_an_owner_for_ruling("decided, owner ok"));
        // P3-15: a person named without the word "owner" is a documented
        // false negative, not an owner citation.
        assert!(!names_an_owner("Alice ruled: skip the rerun"));
    }

    /// #712 P2-1: a decision marker that names no owner must not attribute the
    /// ruling to one -- the nudge would invent an owner to supersede.
    #[test]
    fn decision_markers_without_an_owner_do_not_attribute_one() {
        for note in [
            "we decided to drop it",
            "out of scope for now",
            "reply only",
            "won't fix",
            "filed #123",
            "deferred until Friday",
        ] {
            assert!(!names_an_owner(note), "{note:?} names no owner");
        }
    }

    /// #712 P2-5: the positive branch is the half the negative cases cannot pin.
    #[test]
    fn owner_markers_attribute_the_ruling_to_the_owner() {
        for note in [
            "the owner ruled: drop it",
            "owner ok with the change",
            "owner wants it gone",
            "owner said to skip",
        ] {
            assert!(names_an_owner(note), "{note:?} names the owner");
        }
    }

    /// F0443: owner attribution follows the ruling clause, not the whole note.
    #[test]
    fn names_an_owner_for_ruling_is_scoped_to_the_ruling_clause() {
        assert!(
            !names_an_owner_for_ruling("the owner mentioned it, but decided to rerun"),
            "owner in a different clause must not attribute the ruling"
        );
        assert!(names_an_owner_for_ruling(
            "owner: decided to skip the rerun"
        ));
        assert!(!names_an_owner_for_ruling("decided to rerun"));
    }

    #[test]
    fn detects_later_we_need_to() {
        let sigs = detect_task_intents("Fixed auth; later we need to rotate the signing key");
        assert_eq!(sigs.len(), 1);
        assert_eq!(sigs[0].marker, "later we need to");
    }

    #[test]
    fn no_markers_returns_empty() {
        let sigs = detect_task_intents("Refactored parser");
        assert!(sigs.is_empty());
    }

    #[test]
    fn detects_todo() {
        let sigs = detect_task_intents("TODO: add rate limiting to /mcp");
        assert_eq!(sigs.len(), 1);
        assert_eq!(sigs[0].marker, "todo:");
    }

    #[test]
    fn negated_rule_skipped() {
        let sigs = detect_task_intents("Never TODO: do this");
        assert!(sigs.is_empty());
    }

    #[test]
    fn short_inputs_never_panic() {
        assert!(detect_task_intents("").is_empty());
        assert!(detect_task_intents("a").is_empty());
        assert!(detect_task_intents("TODO").is_empty());
        assert_eq!(
            detect_task_intents("TODO:").len(),
            1,
            "haystack exactly needle-length must match"
        );
        assert!(detect_task_intents("→ later").is_empty());
    }

    #[test]
    fn multibyte_excerpt_does_not_panic() {
        // "TODO: " occupies 6 bytes; 85 x ("İ" + "→") pushes total length far
        // past byte 160, and byte 160 lands mid-codepoint — previously this
        // sliced `text[..160]` on a non-boundary and panicked.
        let filler = "İ→".repeat(85);
        assert!(filler.len() > 160);
        let text = format!("TODO: {filler}");
        let sigs = detect_task_intents(&text);
        assert_eq!(sigs.len(), 1);
        assert_eq!(sigs[0].marker, "todo:");
        assert!(sigs[0].excerpt.starts_with("TODO:"));
        assert!(sigs[0].excerpt.chars().count() <= 160);
    }

    #[test]
    fn ruling_markers_are_detected() {
        let sigs = detect_ruling_signals("Owner: reply only, filed #465");
        let markers: Vec<&str> = sigs.iter().map(|s| s.marker).collect();
        assert_eq!(markers, vec!["reply only", "filed #", "owner:"]);
    }

    #[test]
    fn negated_ruling_is_not_detected() {
        assert!(detect_ruling_signals("we never decided this").is_empty());
        assert!(detect_ruling_signals("Not yet decided; it is not out of scope").is_empty());
        assert!(detect_ruling_signals("Never decided").is_empty());
        assert!(detect_ruling_signals("We haven\u{2019}t decided yet").is_empty());
        assert!(detect_ruling_signals("we can't decide this yet").is_empty());
        assert!(detect_ruling_signals("we cannot call it out of scope").is_empty());
        assert!(detect_ruling_signals("we won't call it out of scope").is_empty());
        assert!(detect_ruling_signals("we wouldn't say decided").is_empty());
        assert!(detect_ruling_signals("we shouldn't call it out of scope").is_empty());
        for apostrophe in ['\u{2018}', '\u{2019}', '\u{201B}', '\u{02BC}', '\u{FF07}'] {
            let note = format!("we haven{apostrophe}t decided yet");
            assert!(detect_ruling_signals(&note).is_empty(), "{note}");
        }
    }

    #[test]
    fn a_negation_in_an_earlier_clause_does_not_hide_a_ruling() {
        let sigs = detect_ruling_signals("No blockers: decided to ship");
        assert_eq!(sigs.len(), 1);
        assert_eq!(sigs[0].marker, "decided");
        let sigs = detect_ruling_signals("Won\u{2019}t fix: the race stays");
        assert_eq!(sigs.len(), 1);
        assert_eq!(sigs[0].marker, "won't fix");
    }

    #[test]
    fn ruling_spans_map_to_original_text_across_curly_apostrophes() {
        let prefix = "I haven\u{2019}t decided yet. ".repeat(20);
        let text = format!("{prefix}Owner ruled: keep the index.");
        let sigs = detect_ruling_signals(&text);
        let sig = sigs
            .iter()
            .find(|s| s.marker == "owner ruled")
            .expect("late ruling");
        let expected_start = text.find("Owner ruled").expect("marker");
        assert_eq!(
            sig.start, expected_start,
            "span must point into the original note, not the apostrophe-normalized copy"
        );
        assert_eq!(&text[sig.start..sig.end], sig.excerpt);
    }

    #[test]
    fn ruling_markers_match_whole_words_only() {
        assert!(detect_ruling_signals("still undecided").is_empty());
        assert!(detect_ruling_signals("landowner: none").is_empty());
        assert!(detect_ruling_signals("decidedly odd").is_empty());
        // A negated first mention does not hide a later ruling.
        let sigs = detect_ruling_signals("we never decided before. Now decided: keep it");
        assert_eq!(sigs.len(), 1);
        assert!(sigs[0].excerpt.starts_with("decided: keep it"));
        for note in [
            "Not decided yet? Now decided: keep it",
            "Not decided yet! Now decided: keep it",
        ] {
            let sigs = detect_ruling_signals(note);
            assert_eq!(sigs.len(), 1, "{note}");
            assert!(sigs[0].excerpt.starts_with("decided: keep it"), "{note}");
        }
    }

    #[test]
    fn owner_phrasings_are_rulings() {
        let markers = |note: &str| -> Vec<&'static str> {
            detect_ruling_signals(note)
                .iter()
                .map(|s| s.marker)
                .collect()
        };
        assert_eq!(
            markers("owner said skip the rerun"),
            vec!["owner said", "skip the"]
        );
        assert_eq!(markers("Owner ruled it stays"), vec!["owner ruled"]);
        assert_eq!(markers("owner wants a plain reply"), vec!["owner wants"]);
        assert_eq!(
            markers("Don\u{2019}t bother with the docs"),
            vec!["don't bother"]
        );
        assert_eq!(markers("dont bother with the docs"), vec!["dont bother"]);
        for verb in RULING_ACTION_VERBS {
            let note = format!("no need to {verb} it");
            assert_eq!(markers(&note), vec!["no need to"], "{note}");
        }
    }

    #[test]
    fn expanded_action_verbs_and_two_word_forms_are_rulings() {
        for note in [
            "no need to rebuild it",
            "no need to recheck it",
            "no need to retry it",
            "no need to revert it",
            "no need to remove it",
            "no need to delete it",
            "no need to merge it",
            "no need to deploy it",
            "no need to review it",
            "no need to re run it",
            "no need to re build it",
            "no need to re check it",
            "no need to re-run it",
        ] {
            let sigs = detect_ruling_signals(note);
            assert_eq!(sigs.len(), 1, "{note}");
            assert_eq!(sigs[0].marker, "no need to", "{note}");
        }
    }

    #[test]
    fn no_need_to_without_an_action_verb_is_not_a_ruling() {
        assert!(detect_ruling_signals("no need to worry").is_empty());
        assert!(detect_ruling_signals("No need to say more").is_empty());
        assert!(detect_ruling_signals("no need to").is_empty());
        assert!(detect_ruling_signals("no need to rerunning").is_empty());
        assert!(detect_ruling_signals("skip theory for now").is_empty());
        assert!(detect_ruling_signals("the owner saidno").is_empty());
        // The negation guard still holds for the new markers.
        assert!(detect_ruling_signals("we never said owner wants it").is_empty());
        assert!(detect_ruling_signals("not sure the owner said so").is_empty());
    }

    #[test]
    fn plain_note_has_no_ruling() {
        assert!(detect_ruling_signals("3 of 5: parser done").is_empty());
        assert!(detect_ruling_signals("").is_empty());
    }

    /// Runs `work` on its own thread and says whether it finished within
    /// `limit`, so a quadratic scan fails the test instead of hanging it.
    fn finishes_within(limit: std::time::Duration, work: impl FnOnce() + Send + 'static) -> bool {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            work();
            let _ = tx.send(());
        });
        rx.recv_timeout(limit).is_ok()
    }

    /// #1057: one-line notes of 20,000 ruling markers finish within a time
    /// bound. Before the fix the negated note did not finish in 10 s. The
    /// one-clause notes (negated, unowned) made the old code reread the
    /// growing clause for every marker; the many-clause notes made it search
    /// the whole text before each marker for separators that never occur.
    /// The negated notes did this in both functions, the unowned ones in
    /// names_an_owner_for_ruling, as detect_ruling_signals stops at their
    /// first marker.
    #[test]
    fn a_note_of_twenty_thousand_markers_is_scanned_in_linear_time() {
        let limit = std::time::Duration::from_secs(3);
        let negated = format!("not {}", "owner wants ".repeat(20_000));
        let negated_clauses = "not decided, ".repeat(20_000);
        let unowned = "decided ".repeat(20_000);
        let unowned_sentences = "decided. ".repeat(20_000);
        for (name, note) in [
            ("negated", negated),
            ("negated clauses", negated_clauses),
            ("unowned", unowned),
            ("unowned sentences", unowned_sentences),
        ] {
            let detect_note = note.clone();
            assert!(
                finishes_within(limit, move || {
                    let _ = detect_ruling_signals(&detect_note);
                }),
                "detect_ruling_signals on the {name} note took over {limit:?}"
            );
            assert!(
                finishes_within(limit, move || {
                    let _ = names_an_owner_for_ruling(&note);
                }),
                "names_an_owner_for_ruling on the {name} note took over {limit:?}"
            );
        }
    }

    /// The clause start as the detector found it before #1057: back to the
    /// last line, sentence, comma, semicolon, colon or dash boundary.
    fn reference_clause_start(text: &str, idx: usize) -> usize {
        [
            "\n",
            ". ",
            "? ",
            "! ",
            ", ",
            "; ",
            ": ",
            " - ",
            " \u{2014} ",
        ]
        .iter()
        .filter_map(|sep| text[..idx].rfind(sep).map(|p| p + sep.len()))
        .max()
        .unwrap_or(0)
    }

    fn reference_negated(text: &str, idx: usize) -> bool {
        let clause = text[reference_clause_start(text, idx)..idx].to_lowercase();
        clause.split_whitespace().any(|w| {
            RULING_NEGATIONS.contains(&w.trim_matches(|c: char| !c.is_alphanumeric() && c != '\''))
        })
    }

    fn reference_mid_word(text: &str, idx: usize, marker: &str) -> bool {
        let end = idx + marker.len();
        text[..idx]
            .chars()
            .next_back()
            .is_some_and(char::is_alphanumeric)
            || (marker.ends_with(|c: char| c.is_ascii_alphanumeric())
                && text[end..]
                    .chars()
                    .next()
                    .is_some_and(char::is_alphanumeric))
    }

    /// `detect_ruling_signals` as it was before #1057, kept to show the
    /// linear scan gives the same results.
    fn reference_detect(text: &str) -> Vec<(&'static str, String, usize, usize)> {
        let (plain, map) = plain_apostrophes_with_map(text);
        let plain = plain.as_str();
        let mut out = Vec::new();
        for &marker in RULING_MARKERS {
            let mut from = 0;
            while let Some(rel) = find_ascii_ci(&plain[from..], marker) {
                let idx = from + rel;
                from = idx + 1;
                let end = idx + marker.len();
                if reference_mid_word(plain, idx, marker) {
                    continue;
                }
                if RULING_MARKERS_NEEDING_ACTION.contains(&marker)
                    && !starts_with_action_verb(&plain[end..])
                {
                    continue;
                }
                if reference_negated(plain, idx) {
                    continue;
                }
                let (_, excerpt_end) = excerpt_at(plain, idx);
                let (s, e) = (map[idx], map[excerpt_end]);
                out.push((marker, text[s..e].to_string(), s, e));
                break;
            }
        }
        out
    }

    /// `names_an_owner_for_ruling` as it was before #1057.
    fn reference_owner_for_ruling(text: &str) -> bool {
        let text = &plain_apostrophes(text);
        for &marker in RULING_MARKERS {
            let mut from = 0;
            while let Some(rel) = find_ascii_ci(&text[from..], marker) {
                let idx = from + rel;
                from = idx + 1;
                let end = idx + marker.len();
                if reference_mid_word(text, idx, marker) {
                    continue;
                }
                if RULING_MARKERS_NEEDING_ACTION.contains(&marker)
                    && !starts_with_action_verb(&text[end..])
                {
                    continue;
                }
                if reference_negated(text, idx) {
                    continue;
                }
                let clause_start = reference_clause_start(text, idx);
                let clause_end = text[end..]
                    .find(['.', '!', '?', '\n'])
                    .map(|i| end + i + 1)
                    .unwrap_or(text.len());
                if names_an_owner(&text[clause_start..clause_end]) {
                    return true;
                }
            }
        }
        false
    }

    /// #1057: the linear scan finds exactly what the old clause rescan found,
    /// on notes built from markers, negations, clause boundaries, apostrophe
    /// forms and punctuation in many orders.
    #[test]
    fn the_linear_scan_matches_the_old_detector() {
        const PIECES: &[&str] = &[
            "owner wants",
            "Owner said",
            "OWNER RULED",
            "owner ok",
            "owner:",
            "homeowner:",
            "decided",
            "undecided",
            "out of scope",
            "won't fix",
            "filed #",
            "deferred until",
            "don't bother",
            "skip the",
            "no need to",
            "rerun",
            "re run",
            "worry",
            "not",
            "NOT",
            "never",
            "won\u{2019}t",
            "can't",
            "no",
            "nothing",
            " ",
            "  ",
            "\t",
            "\n",
            ". ",
            ", ",
            "; ",
            ": ",
            " - ",
            " \u{2014} ",
            "?",
            "!",
            ".",
            "(",
            ")",
            "'",
            "\u{2019}",
            "-",
            "x",
            "\u{e9}",
            "\u{212a}",
            "said",
            "it",
            "x_owner ok",
            "_owner:",
            "owner_",
        ];
        let mut state: u64 = 0x1057_1057;
        let mut next = move || {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (state >> 33) as usize
        };
        for _ in 0..4000 {
            let len = next() % 24;
            let note: String = (0..len).map(|_| PIECES[next() % PIECES.len()]).collect();
            let got: Vec<_> = detect_ruling_signals(&note)
                .into_iter()
                .map(|s| (s.marker, s.excerpt, s.start, s.end))
                .collect();
            assert_eq!(got, reference_detect(&note), "{note:?}");
            assert_eq!(
                names_an_owner_for_ruling(&note),
                reference_owner_for_ruling(&note),
                "{note:?}"
            );
        }
    }
}
