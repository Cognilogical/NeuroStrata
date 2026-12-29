use super::*;
use std::time::Duration;

fn slot() -> HolderSlot {
    HolderSlot::default()
}

/// A store turn held through `slot`, as the read and write paths hold it.
fn turn(slot: &HolderSlot, what: &'static str, caller: Option<StoreCaller>) -> StoreTurn {
    let guard = Arc::new(tokio::sync::Mutex::new(()))
        .try_lock_owned()
        .expect("the turn is free");
    let site = std::panic::Location::caller();
    StoreTurn::new(HolderMark::claim(slot, what, site, caller), guard)
}

fn caller(label: &str, namespace: Option<&str>) -> Option<StoreCaller> {
    Some(StoreCaller {
        label: label.to_string(),
        namespace: namespace.map(str::to_string),
    })
}

fn busy_reading() -> anyhow::Error {
    StoreBusy {
        operation: "reading the database".to_string(),
        budget: Duration::from_millis(250),
        dispatched: false,
        held_by: None,
    }
    .into()
}

fn described(slot: &HolderSlot) -> Option<String> {
    read_holder(slot).map(|h| h.describe_full())
}

async fn holder_test_store() -> LadybugStore {
    let dir = std::env::temp_dir().join(format!("ns-holder-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("create temp test dir");
    let mut store = LadybugStore::for_testing(dir.join("db"), 4).expect("open temp database");
    store.test_cleanup_dir = Some(TestCleanupDir(dir));
    store.init("probe").await.expect("create the schema");
    store
}

#[test]
fn a_mark_names_its_holder_and_clears_only_its_own_token() {
    let slot = slot();
    let site = std::panic::Location::caller();
    let first = HolderMark::claim(&slot, "first", site, caller("mcp:a", Some("alpha")));
    let text = described(&slot).expect("slot is set");
    assert!(text.starts_with("first at "), "{text}");
    assert!(
        text.contains(&format!("{}:{}", site.file(), site.line())),
        "{text}"
    );
    assert!(text.contains("(mcp:a ns=alpha)"), "{text}");

    // A later holder overwrites the slot; the earlier mark must not clear it.
    let second = HolderMark::claim(&slot, "second", site, None);
    drop(first);
    let text = described(&slot).expect("second still holds");
    assert!(text.starts_with("second at "), "{text}");
    assert!(text.contains("(untagged)"), "{text}");

    drop(second);
    assert!(described(&slot).is_none());
}

#[test]
fn a_busy_message_names_a_holder_in_the_same_namespace() {
    let slot = slot();
    let _mark = HolderMark::claim(
        &slot,
        "writing a memory",
        std::panic::Location::caller(),
        caller("subscriber:guard_event_log", Some("alpha")),
    );
    let mut err = busy_reading();
    let viewer = caller("mcp:neurostrata_search_memory", Some("alpha"));
    annotate_store_busy(
        &mut err,
        &slot,
        read_holder(&slot).as_ref(),
        viewer.as_ref(),
    );
    let text = store_busy_message(&err).expect("still a busy error");
    assert!(
            text.starts_with(
                "the database is busy: reading the database did not finish within 250ms. \
                 No statement was dispatched, so retrying is safe. Turn held by writing a memory at "
            ),
            "{text}"
        );
    assert!(
        text.contains("(subscriber:guard_event_log ns=alpha) for "),
        "{text}"
    );
    // The held time is the holder's elapsed time, with one decimal.
    let held = text
        .rsplit_once(" for ")
        .and_then(|(_, rest)| rest.strip_suffix("s."))
        .expect("ends with the held time");
    assert_eq!(
        held.split_once('.').map(|(_, d)| d.len()),
        Some(1),
        "{text}"
    );
    let held: f64 = held.parse().expect("held time is a number");
    assert!((0.0..5.0).contains(&held), "{text}");
}

#[test]
fn a_long_turn_is_logged_with_its_namespace() {
    let slot = slot();
    let turn = turn(
        &slot,
        "reading the database",
        caller("mcp:neurostrata_context_plan", Some("other-project")),
    );
    {
        let mut held = slot.holder.lock().unwrap();
        let holder = held.as_mut().expect("held");
        holder.since = std::time::Instant::now()
            .checked_sub(LONG_TURN_WARN + Duration::from_secs(1))
            .expect("the clock is past three seconds");
    }
    let logs = crate::util::CapturedLogs::default();
    tracing::dispatcher::with_default(&logs.warn_dispatch(), || drop(turn));
    let text = logs.text();
    assert!(
        text.contains("long store turn: reading the database at "),
        "{text}"
    );
    assert!(
        text.contains("(mcp:neurostrata_context_plan ns=other-project) for "),
        "{text}"
    );
}

/// The slot clears before the turn is released, but the long-turn line
/// is written after it, so a slow log sink never holds the turn.
#[test]
fn a_long_turn_is_logged_after_the_turn_is_released() {
    let lock = Arc::new(tokio::sync::Mutex::new(()));
    let slot = slot();
    let guard = Arc::clone(&lock)
        .try_lock_owned()
        .expect("the turn is free");
    let turn = StoreTurn::new(
        HolderMark::claim(&slot, "a long write", std::panic::Location::caller(), None),
        guard,
    );
    {
        let mut held = slot.holder.lock().unwrap();
        let holder = held.as_mut().expect("held");
        holder.since = std::time::Instant::now()
            .checked_sub(LONG_TURN_WARN + Duration::from_secs(1))
            .expect("the clock is past three seconds");
    }
    let turn_free_when_logged = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (seen, probe) = (Arc::clone(&turn_free_when_logged), Arc::clone(&lock));
    let dispatch = tracing::Dispatch::new(
        tracing_subscriber::fmt()
            .with_writer(move || {
                seen.lock().unwrap().push(probe.try_lock().is_ok());
                std::io::sink()
            })
            .with_max_level(tracing::Level::WARN)
            .finish(),
    );
    tracing::dispatcher::with_default(&dispatch, || drop(turn));
    assert_eq!(*turn_free_when_logged.lock().unwrap(), vec![true]);
    assert!(read_holder(&slot).is_none());
}

#[test]
fn a_short_turn_is_not_logged() {
    let slot = slot();
    let mark = HolderMark::claim(&slot, "a quick read", std::panic::Location::caller(), None);
    let logs = crate::util::CapturedLogs::default();
    tracing::dispatcher::with_default(&logs.warn_dispatch(), || drop(mark));
    assert_eq!(logs.text(), "");
}

#[test]
fn a_differently_cased_namespace_does_not_see_the_holder_namespace() {
    let slot = slot();
    let _mark = HolderMark::claim(
        &slot,
        "writing a memory",
        std::panic::Location::caller(),
        caller("subscriber:guard_event_log", Some("Alpha")),
    );
    let mut err = busy_reading();
    let viewer = caller("mcp:neurostrata_search_memory", Some("alpha"));
    annotate_store_busy(
        &mut err,
        &slot,
        read_holder(&slot).as_ref(),
        viewer.as_ref(),
    );
    let text = store_busy_message(&err).expect("still a busy error");
    assert!(text.starts_with("the database is busy: "), "{text}");
    assert!(
        text.contains("(subscriber:guard_event_log, another namespace) for "),
        "{text}"
    );
    assert!(!text.contains("Alpha"), "{text}");
}

#[test]
fn a_busy_message_does_not_name_another_namespace() {
    let slot = slot();
    let _mark = HolderMark::claim(
        &slot,
        "reading the database",
        std::panic::Location::caller(),
        caller("mcp:neurostrata_context_plan", Some("other-project")),
    );
    for viewer in [
        caller("mcp:neurostrata_task_claim", Some("alpha")),
        caller("http:/validate", None),
        None,
    ] {
        let mut err = busy_reading();
        annotate_store_busy(
            &mut err,
            &slot,
            read_holder(&slot).as_ref(),
            viewer.as_ref(),
        );
        let text = store_busy_message(&err).expect("still a busy error");
        assert!(
            text.contains("(mcp:neurostrata_context_plan, another namespace) for "),
            "{viewer:?}: {text}"
        );
        assert!(!text.contains("other-project"), "{viewer:?}: {text}");
    }
    // The daemon log keeps the namespace (the logged line itself is
    // checked in a_long_turn_is_logged_with_its_namespace).
    assert!(
        described(&slot).expect("held").contains("ns=other-project"),
        "the log text names the namespace"
    );
}

/// A caller that gives up is logged with the holder's full tag. More
/// give-ups on the same store within the interval are not logged, and
/// another store has its own limit.
#[test]
fn a_busy_wait_is_logged_once_per_interval_for_each_store() {
    let viewer = caller("mcp:neurostrata_task_claim", Some("alpha"));
    let give_up = |slot: &HolderSlot| {
        let logs = crate::util::CapturedLogs::default();
        tracing::dispatcher::with_default(&logs.warn_dispatch(), || {
            annotate_store_busy(
                &mut busy_reading(),
                slot,
                read_holder(slot).as_ref(),
                viewer.as_ref(),
            );
        });
        logs.text()
    };
    let holder = || caller("mcp:neurostrata_context_plan", Some("other-project"));
    let (first, second) = (slot(), slot());
    let _first_turn = turn(&first, "reading the database", holder());
    let _second_turn = turn(&second, "reading the database", holder());

    let text = give_up(&first);
    assert!(
        text.contains(
            "store busy for reading the database (mcp:neurostrata_task_claim ns=alpha): \
                 turn held by reading the database at "
        ),
        "{text}"
    );
    assert!(
        text.contains("(mcp:neurostrata_context_plan ns=other-project) for "),
        "{text}"
    );

    assert!(
        first.last_busy_warn.lock().unwrap().is_some(),
        "the warning is recorded"
    );
    // Pin the last warning to now, so a slow run cannot pass the interval.
    *first.last_busy_warn.lock().unwrap() = Some(std::time::Instant::now());
    assert_eq!(give_up(&first), "");
    assert!(give_up(&second).contains("store busy for "));

    *first.last_busy_warn.lock().unwrap() = Some(
        std::time::Instant::now()
            .checked_sub(BUSY_WARN_INTERVAL)
            .expect("the clock is past five seconds"),
    );
    assert!(give_up(&first).contains("store busy for "));
}

/// The namespace is the raw request argument, so a newline in it must
/// not start a line of its own in the log or in the error text.
#[test]
fn a_namespace_with_a_newline_stays_on_one_line() {
    let slot = slot();
    let forged = || caller("mcp:neurostrata_list_namespaces", Some("a\nWARN forged\r"));
    let _turn = turn(&slot, "reading the database", forged());
    let mut err = busy_reading();
    let logs = crate::util::CapturedLogs::default();
    tracing::dispatcher::with_default(&logs.warn_dispatch(), || {
        annotate_store_busy(
            &mut err,
            &slot,
            read_holder(&slot).as_ref(),
            forged().as_ref(),
        );
    });
    let logged = logs.text();
    assert_eq!(logged.lines().count(), 1, "{logged}");
    let told = store_busy_message(&err).expect("still a busy error");
    for text in [&logged, &told] {
        // The fixed frame stays literal; only user-controlled components are escaped.
        assert!(text.contains(r"ns=a\nWARN\u{20}forged\r)"), "{text}");
    }
    // Ordinary names, accented ones included, print unchanged.
    let plain = caller("mcp:x", Some("caf\u{e9} \"p\"")).expect("a caller");
    assert_eq!(plain.full(), "mcp:x ns=caf\u{e9}\\u{20}\"p\"");
    // So do other line breaks, direction marks and a literal backslash.
    let odd = caller("mcp:x", Some("a\u{2028}b\u{202e}c\\n")).expect("a caller");
    assert_eq!(odd.full(), r"mcp:x ns=a\u{2028}b\u{202e}c\\n");
    // Invisible format/zero-width chars are escaped so they cannot spoof fields.
    let invis = caller("mcp:x", Some("a\u{200b}b\u{2060}c\u{00a0}d\u{feff}e")).expect("a caller");
    assert_eq!(
        invis.full(),
        r"mcp:x ns=a\u{200b}b\u{2060}c\u{a0}d\u{feff}e"
    );
    // Every Default_Ignorable range is covered, including variation selectors,
    // tag characters, and the supplementary-plane format blocks.
    let invis_ranges = caller(
        "mcp:x",
        Some("a\u{180b}b\u{fe0f}c\u{fff0}d\u{1bca0}e\u{1d173}f\u{e0001}g\u{e0100}h\u{e0fff}"),
    )
    .expect("a caller");
    assert_eq!(
        invis_ranges.full(),
        r"mcp:x ns=a\u{180b}b\u{fe0f}c\u{fff0}d\u{1bca0}e\u{1d173}f\u{e0001}g\u{e0100}h\u{e0fff}"
    );
    // Field-structure chars (parens, equals) in the namespace value must
    // not survive raw, or a crafted namespace can spoof the frame.
    let field = caller("mcp:x", Some("a (b)=c")).expect("a caller");
    assert_eq!(field.full(), r"mcp:x ns=a\u{20}\u{28}b\u{29}\u{3d}c");
    // Raw label is user-controlled too.
    let crafted_label = caller("mcp:x y", Some("ns")).expect("a caller");
    assert_eq!(crafted_label.full(), "mcp:x\\u{20}y ns=ns");
    let long = caller("mcp:x", Some(&"n".repeat(5_000))).expect("a caller");
    let long_full = long.full();
    assert!(long_full.ends_with("..."), "{long_full}");
    // 200 input chars are kept; frame stays literal.
    assert_eq!(long_full.chars().count(), MAX_TAG_CHARS + 3);
}

/// The error names the turn the caller waited on from the start, and a
/// later holder only as what it is.
#[test]
fn a_busy_message_keeps_the_holder_from_the_start_of_the_wait() {
    let slot = slot();
    let told = |waited_on: Option<&TurnHolder>| {
        let mut err = busy_reading();
        annotate_store_busy(&mut err, &slot, waited_on, None);
        store_busy_message(&err).expect("still a busy error")
    };
    let site = std::panic::Location::caller();
    let first = HolderMark::claim(&slot, "the first read", site, caller("mcp:a", None));
    let mut waited_on = read_holder(&slot).expect("held");
    waited_on.seen = Some(waited_on.since + Duration::from_millis(300));

    let same = told(Some(&waited_on));
    assert!(
        same.contains("Turn held by the first read at ") && !same.contains("wait began"),
        "{same}"
    );
    drop(first);
    let released = told(Some(&waited_on));
    assert!(
        released.contains("Turn held by the first read at ")
            && released.ends_with("(mcp:a) for 0.3s when the wait began, released since."),
        "{released}"
    );
    let _second = HolderMark::claim(&slot, "the second read", site, caller("mcp:b", None));
    let changed = told(Some(&waited_on));
    assert!(
        changed.contains("Turn held by the first read at ")
            && changed.contains("(mcp:a) for 0.3s when the wait began, now by the second read at ")
            && changed.contains("(mcp:b) for "),
        "{changed}"
    );
    let unseen = told(None);
    assert!(
        unseen.contains("Turn held by the second read at ")
            && unseen.ends_with("s when the wait ended."),
        "{unseen}"
    );
}

/// Through the store: the turn passes to a caller that queued earlier,
/// and the one that gives up still names the holder it found.
#[tokio::test]
async fn a_reader_names_the_holder_it_found_after_the_turn_moved_on() {
    let store = holder_test_store().await;
    let take = |what: &'static str, budget: Duration| {
        store.acquire_write_turn_within(what, budget, std::panic::Location::caller())
    };
    let first = take("the first turn", Duration::from_secs(5))
        .await
        .expect("turn is free");
    let long = Duration::from_secs(30);
    let (second, err, ()) = tokio::join!(
        biased;
        take("the second turn", long),
        take("the late read", Duration::from_secs(1)),
        async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            drop(first);
        }
    );
    let _second = second.expect("the queued caller gets the turn");
    let text = match err {
        Ok(_) => panic!("the late read must not get the turn"),
        Err(err) => store_busy_message(&err).expect("busy"),
    };
    assert!(
        text.contains("Turn held by the first turn at ")
            && text.contains("when the wait began, now by the second turn at "),
        "{text}"
    );
}

/// A turn nobody waits for is logged while it is held, again only once
/// its held time has doubled, and a new turn on its own.
#[test]
fn a_turn_still_held_is_logged_before_it_is_released() {
    let slot = slot();
    let mut logged = None;
    let mut check = || {
        let logs = crate::util::CapturedLogs::default();
        tracing::dispatcher::with_default(&logs.warn_dispatch(), || {
            warn_if_still_held(&slot, &mut logged);
        });
        logs.text()
    };
    let held_for = |secs: u64| {
        let mut held = slot.holder.lock().unwrap();
        held.as_mut().expect("held").since = std::time::Instant::now()
            .checked_sub(Duration::from_secs(secs))
            .expect("the clock is past a minute");
    };
    assert_eq!(check(), "", "nothing is held");
    let first = turn(&slot, "a stuck read", caller("mcp:a", Some("alpha")));
    assert_eq!(check(), "", "held for a moment");
    held_for(10);
    let text = check();
    assert!(
        text.contains("store turn still held: a stuck read at ")
            && text.contains("(mcp:a ns=alpha) for 10."),
        "{text}"
    );
    assert_eq!(check(), "", "logged a moment ago");
    held_for(30);
    assert!(check().contains("a stuck read at "), "held much longer");
    let logs = crate::util::CapturedLogs::default();
    tracing::dispatcher::with_default(&logs.warn_dispatch(), || drop(first));

    let _second = turn(&slot, "another read", None);
    held_for(10);
    assert!(check().contains("another read at "), "a new turn");
}

/// The watch itself, as the daemon runs it: it keeps going, and logs one
/// held turn once.
#[tokio::test]
async fn the_turn_watch_logs_a_held_turn_that_nobody_waits_for() {
    use tracing::instrument::WithSubscriber;
    let store = holder_test_store().await;
    let _held = store
        .acquire_write_turn_within(
            "a stuck write",
            Duration::from_secs(5),
            std::panic::Location::caller(),
        )
        .await
        .expect("turn is free");
    {
        let mut held = store.turn_holder.holder.lock().unwrap();
        held.as_mut().expect("held").since = std::time::Instant::now()
            .checked_sub(Duration::from_secs(60))
            .expect("the clock is past a minute");
    }
    let logs = crate::util::CapturedLogs::default();
    let watch = store
        .watch_held_turn()
        .with_subscriber(logs.warn_dispatch());
    tokio::time::timeout(Duration::from_millis(3_500), watch)
        .await
        .expect_err("the watch does not end by itself");
    let text = logs.text();
    assert_eq!(
        text.matches("still held: a stuck write at ").count(),
        1,
        "{text}"
    );
}

#[tokio::test]
async fn spawned_work_keeps_its_caller() {
    let seen = with_store_caller("mcp:x".to_string(), Some("alpha".to_string()), async {
        let carried = tokio::spawn(as_current_caller(async { current_store_caller() }));
        let job = tokio::spawn(in_background("checkpoint", async {
            current_store_caller()
        }));
        (carried.await.unwrap(), job.await.unwrap())
    })
    .await;
    assert_eq!(seen.0, caller("mcp:x", Some("alpha")));
    assert_eq!(seen.1, caller("background:checkpoint", None));
    assert_eq!(
        as_current_caller(async { current_store_caller() }).await,
        None
    );
}

/// Whether a source line starts a task or thread spawn. Any `spawn` with
/// arguments counts (`tokio::spawn`, `spawn_blocking`, `spawn_local`,
/// `thread::spawn`, a `JoinSet`'s `.spawn`, ...), but a bare
/// `Command::spawn()` starts a process, not a task.
fn is_spawn_call(code: &str) -> bool {
    let mut rest = code;
    while let Some(at) = rest.find("spawn") {
        let before = rest[..at].chars().next_back();
        let after = &rest[at + "spawn".len()..];
        let at_word_start = !matches!(before, Some(c) if c.is_alphanumeric() || c == '_');
        // A function *named* spawn is a definition, not a call site.
        let definition = rest[..at].trim_end().ends_with("fn");
        let calls = after
            .strip_prefix('(')
            .is_some_and(|args| !args.trim_start().starts_with(')'))
            || ["_blocking(", "_local(", "_unchecked("]
                .iter()
                .any(|suffix| after.starts_with(suffix));
        if at_word_start && calls && !definition {
            return true;
        }
        rest = after;
    }
    false
}

/// Whether an attribute line is a `cfg` that holds under test, so a module
/// it precedes is test-only. `#[cfg(not(test))]` is not.
fn is_cfg_test(attr: &str) -> bool {
    let Some(cond) = attr
        .trim()
        .strip_prefix("#[cfg(")
        .and_then(|rest| rest.strip_suffix(")]"))
    else {
        return false;
    };
    let cond: String = cond.chars().filter(|c| !c.is_whitespace()).collect();
    let mentions_test = cond
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .any(|word| word == "test");
    mentions_test && !cond.contains("not(test)")
}

/// The source with comments, strings and char literals blanked to spaces,
/// one line each, so a scan sees only code. Lengths and line breaks stay.
fn mask_source(text: &str) -> Vec<String> {
    #[derive(Clone, Copy)]
    enum State {
        Normal,
        LineComment,
        BlockComment(usize),
        Str { escaped: bool },
        RawStr { hashes: usize },
        Char { escaped: bool },
    }
    fn spaces(n: usize) -> String {
        " ".repeat(n)
    }
    let mut state = State::Normal;
    let mut out = Vec::new();
    for line in text.lines() {
        let chars: Vec<char> = line.chars().collect();
        let mut masked = String::with_capacity(line.len());
        let mut i = 0;
        while i < chars.len() {
            let c = chars[i];
            match state {
                State::Normal => match c {
                    '/' if chars.get(i + 1) == Some(&'/') => {
                        state = State::LineComment;
                        masked.push_str("  ");
                        i += 2;
                    }
                    '/' if chars.get(i + 1) == Some(&'*') => {
                        state = State::BlockComment(1);
                        masked.push_str("  ");
                        i += 2;
                    }
                    '"' => {
                        state = State::Str { escaped: false };
                        masked.push(' ');
                        i += 1;
                    }
                    '\'' => {
                        // A lifetime (`'a`) is code; `'a'` is a char.
                        let next = chars.get(i + 1);
                        let after = chars.get(i + 2);
                        let lifetime = matches!(next, Some(n) if n.is_alphanumeric() || *n == '_')
                            && after != Some(&'\'');
                        if lifetime {
                            masked.push('\'');
                        } else {
                            state = State::Char { escaped: false };
                            masked.push(' ');
                        }
                        i += 1;
                    }
                    'r' | 'b' => {
                        // A raw string: `r"..."`, `r#"..."#`, `br#"..."#`.
                        let mut j = i + 1;
                        if c == 'b' && chars.get(j) == Some(&'r') {
                            j += 1;
                        }
                        let is_raw = c == 'r' || chars.get(i + 1) == Some(&'r');
                        let mut hashes = 0;
                        while is_raw && chars.get(j) == Some(&'#') {
                            hashes += 1;
                            j += 1;
                        }
                        if is_raw && chars.get(j) == Some(&'"') {
                            state = State::RawStr { hashes };
                            masked.push_str(&spaces(j + 1 - i));
                            i = j + 1;
                            continue;
                        }
                        masked.push(c);
                        i += 1;
                    }
                    _ => {
                        masked.push(c);
                        i += 1;
                    }
                },
                State::LineComment => {
                    masked.push(' ');
                    i += 1;
                }
                State::BlockComment(depth) => {
                    if c == '/' && chars.get(i + 1) == Some(&'*') {
                        state = State::BlockComment(depth + 1);
                        masked.push_str("  ");
                        i += 2;
                    } else if c == '*' && chars.get(i + 1) == Some(&'/') {
                        state = if depth == 1 {
                            State::Normal
                        } else {
                            State::BlockComment(depth - 1)
                        };
                        masked.push_str("  ");
                        i += 2;
                    } else {
                        masked.push(' ');
                        i += 1;
                    }
                }
                State::Str { escaped } => {
                    masked.push(' ');
                    state = if escaped {
                        State::Str { escaped: false }
                    } else if c == '\\' {
                        State::Str { escaped: true }
                    } else if c == '"' {
                        State::Normal
                    } else {
                        State::Str { escaped: false }
                    };
                    i += 1;
                }
                State::RawStr { hashes } => {
                    let closed = c == '"'
                        && chars[i + 1..]
                            .iter()
                            .take(hashes)
                            .filter(|h| **h == '#')
                            .count()
                            == hashes;
                    if closed {
                        state = State::Normal;
                        masked.push_str(&spaces(hashes + 1));
                        i += hashes + 1;
                    } else {
                        masked.push(' ');
                        i += 1;
                    }
                }
                State::Char { escaped } => {
                    masked.push(' ');
                    state = if escaped || c == '\\' {
                        State::Char { escaped: !escaped }
                    } else if c == '\'' {
                        State::Normal
                    } else {
                        State::Char { escaped: false }
                    };
                    i += 1;
                }
            }
        }
        // A line comment ends with its line; so does an unclosed char
        // literal (a lifetime whose quote we mistook for a literal).
        state = match state {
            State::LineComment | State::Char { .. } => State::Normal,
            other => other,
        };
        out.push(masked);
    }
    out
}

/// The spawn call sites in one source text, as (line number, code), in
/// order. Inline test modules are skipped only when a `cfg` that holds
/// under test precedes their `mod`, so production modules are still
/// scanned however they are nested.
fn spawn_sites(text: &str) -> Vec<(usize, String)> {
    fn bracket_delta(code: &str) -> i32 {
        let opens = code.chars().filter(|c| matches!(c, '(' | '[')).count() as i32;
        let closes = code.chars().filter(|c| matches!(c, ')' | ']')).count() as i32;
        opens - closes
    }
    let masked = mask_source(text);
    let lines: Vec<&str> = text.lines().collect();
    let mut sites = Vec::new();
    let mut test_module: Option<usize> = None;
    let mut cfg_test = false;
    // An attribute may span lines (`#[allow(` ... `)]`): stay with it.
    let mut attribute_depth = 0;
    for (i, code) in masked.iter().enumerate() {
        let code = code.trim_start();
        let indent = masked[i].len() - code.len();
        if let Some(module_indent) = test_module {
            // rustfmt closes the module at its own indentation; nested
            // blocks and items close deeper.
            if code == "}" && indent == module_indent {
                test_module = None;
            }
            continue;
        }
        if cfg_test {
            if attribute_depth > 0 {
                attribute_depth += bracket_delta(code);
                continue;
            }
            if code.contains("mod ") && code.ends_with('{') {
                test_module = Some(indent);
                cfg_test = false;
                continue;
            }
            if code.starts_with("#[") {
                attribute_depth = bracket_delta(code);
                continue;
            }
            if !code.starts_with("//") && !code.is_empty() {
                cfg_test = false;
            }
        }
        if is_cfg_test(code) {
            cfg_test = true;
            continue;
        }
        if !is_spawn_call(code) {
            continue;
        }
        sites.push((i + 1, lines[i].trim_start().to_string()));
    }
    sites
}

/// Spawned tasks that never use the store, by file and the exact source
/// line that spawns them, with why each is safe. Naming each site, not a
/// per-file count, means one unnamed spawn cannot replace another.
const SPAWNS_WITHOUT_STORE: &[(&str, &str, &str)] = &[
        (
            "src/community.rs",
            "tokio::task::spawn_blocking(move || detect_communities_with_resolution(&edges, resolution))",
            "Leiden detection over an in-memory edge list",
        ),
        (
            "src/daemon.rs",
            "tokio::spawn({",
            "the judgment provider health probe: it logs a result",
        ),
        (
            "src/daemon.rs",
            "turn_watch.spawn(store.watch_held_turn());",
            "the turn watch: it reads the holder slot and takes no turn",
        ),
        (
            "src/embed.rs",
            "let mut embeddings = tokio::task::spawn_blocking(move || -> Result<Vec<Vec<f32>>> {",
            "fastembed inference on the blocking pool",
        ),
        (
            "src/embed.rs",
            "let embeddings = tokio::task::spawn_blocking(move || -> Result<Vec<Vec<f32>>> {",
            "fastembed inference on the blocking pool",
        ),
        (
            "src/ingest_jobs.rs",
            "tokio::task::spawn_blocking(move || {",
            "canonicalizing a directory path",
        ),
        (
            "src/procmem.rs",
            "Some(every) => tokio::spawn(run_sampler(log_path(), every, stop)),",
            "the memory sampler task",
        ),
        (
            "src/procmem.rs",
            "None => tokio::spawn(async {}),",
            "the memory sampler task when sampling is off",
        ),
        (
            "src/procmem.rs",
            "match tokio::task::spawn_blocking(move || {",
            "sampling and appending memory statistics",
        ),
        (
            "src/server.rs",
            "let train_res = tokio::task::spawn_blocking(move || {",
            "KGE training reads the graph export and writes model files",
        ),
        (
            "src/synaptic_mesh/cli.rs",
            "mesh_runtime().spawn(async move {",
            "a blocking bridge onto the mesh runtime",
        ),
        (
            "src/synaptic_mesh/cli.rs",
            "tokio::spawn(async move {",
            "the mesh reactor loop",
        ),
        (
            "src/synaptic_mesh/mesh_service.rs",
            "s.spawn(|| {",
            "a scoped thread joining one federated mesh request",
        ),
        (
            "src/synaptic_mesh/nats.rs",
            "tokio::spawn(async move {",
            "serving one mesh peer connection",
        ),
        (
            "src/synaptic_mesh/p2p.rs",
            "tokio::spawn(async move {",
            "accepting mesh connections",
        ),
        (
            "src/synaptic_mesh/p2p.rs",
            "tokio::spawn(async move {",
            "handling one inbound mesh stream",
        ),
        (
            "src/synaptic_mesh/storage.rs",
            "let stdout_reader = match std::thread::Builder::new().spawn(move || {",
            "draining a git child's stdout pipe",
        ),
        (
            "src/synaptic_mesh/storage.rs",
            "let stderr_reader = match std::thread::Builder::new().spawn(move || {",
            "draining a git child's stderr pipe",
        ),
        (
            "src/synaptic_mesh/storage.rs",
            "let _ = std::thread::Builder::new().spawn(move || {",
            "reaping a git child",
        ),
        (
            "src/judgment/laya_onnx.rs",
            "tokio::task::spawn_blocking(move || {",
            "fetching a model artifact",
        ),
        (
            "src/judgment/laya_onnx.rs",
            "let judgments = tokio::task::spawn_blocking(move || {",
            "ONNX inference",
        ),
        (
            "src/judgment/laya_onnx.rs",
            "match tokio::task::spawn_blocking(move || {",
            "probing a model artifact",
        ),
        (
            "src/rdf/sparql.rs",
            "let timer_handle = tokio::spawn({",
            "a query deadline timer",
        ),
        (
            "src/rdf/sparql.rs",
            "let timer_handle = tokio::spawn({",
            "a query deadline timer",
        ),
        (
            "src/rdf/sparql.rs",
            "let timer_handle = tokio::spawn({",
            "a query deadline timer",
        ),
        (
            "src/rdf/sparql.rs",
            "let timer_handle = tokio::spawn({",
            "a query deadline timer",
        ),
        (
            "src/rdf/sparql.rs",
            "tokio::task::spawn_blocking(move || -> Result<(String, usize, bool, bool), String> {",
            "SPARQL evaluation over an in-memory dataset",
        ),
        (
            "src/rdf/sparql.rs",
            "tokio::task::spawn_blocking(move || -> Result<(String, usize, bool, bool), String> {",
            "SPARQL evaluation over an in-memory dataset",
        ),
        (
            "src/rdf/sparql.rs",
            "let eval_join = tokio::task::spawn_blocking(move || -> Result<bool, String> {",
            "SPARQL evaluation over an in-memory dataset",
        ),
        (
            "src/rdf/sparql.rs",
            "let eval_join = tokio::task::spawn_blocking(move || -> Result<bool, String> {",
            "SPARQL evaluation over an in-memory dataset",
        ),
        (
            "src/guard/sandbox.rs",
            "let _ = tokio::task::spawn_blocking(move || {",
            "parking leftover sandbox containers once per process",
        ),
        (
            "src/guard/sandbox.rs",
            "let result = match tokio::task::spawn_blocking(move || {",
            "removing one sandbox container",
        ),
        (
            "src/guard/sandbox.rs",
            "let mut stdout_task = tokio::spawn(read_pipe(child.stdout.take()));",
            "reading a sandbox child's stdout pipe",
        ),
        (
            "src/guard/sandbox.rs",
            "let mut stderr_task = tokio::spawn(read_pipe(child.stderr.take()));",
            "reading a sandbox child's stderr pipe",
        ),
        (
            "src/task/mod.rs",
            "let mut embed_handle = tokio::spawn(async move { emb2.embed(&note_owned).await });",
            "embedding a note",
        ),
        (
            "src/task/mod.rs",
            "match tokio::time::timeout(budget, tokio::task::spawn_blocking(work)).await {",
            "the bounded blocking helper: its callers pass compute closures",
        ),
        (
            "src/task/mod.rs",
            "if let Err(err) = tokio::task::spawn_blocking(move || {",
            "persisting the session file",
        ),
        (
            "src/task/mod.rs",
            "let named = match tokio::task::spawn_blocking(move || -> std::io::Result<Option<Named>> {",
            "reading the session file",
        ),
        (
            "src/task/mod.rs",
            "match tokio::task::spawn_blocking(move || -> std::io::Result<()> {",
            "writing the session file",
        ),
        (
            "src/store/ladybug/turn.rs",
            "match tokio::task::spawn_blocking(move || {",
            "acquiring the cross-process cap lock",
        ),
        (
            "src/store/ladybug/turn.rs",
            "tokio::task::spawn_blocking(move || {",
            "an engine call under a turn the async caller already holds and names",
        ),
        (
            "src/store/ladybug/turn.rs",
            "tokio::task::spawn_blocking(move || {",
            "an engine call under a turn the async caller already holds and names",
        ),
        (
            "src/semantic_eval/competency.rs",
            "let timer = tokio::spawn({",
            "a query deadline timer",
        ),
        (
            "src/semantic_eval/competency.rs",
            "let eval_join = tokio::task::spawn_blocking(move || -> Result<ActualOutcome> {",
            "competency evaluation over an in-memory dataset",
        ),
        (
            "src/parser/ingest.rs",
            "scope.spawn(move || {",
            "a scoped parser thread",
        ),
        (
            "src/parser/ingest.rs",
            "let producer = tokio::task::spawn_blocking(move || {",
            "the blocking producer walks and parses files",
        ),
        (
            "src/server/tests/task_supersede.rs",
            "let supersede = tokio::spawn(handle_supersede_memory(",
            "a test supersede held at a gate while a claim races it",
        ),
        (
            "src/server/tests/task_supersede.rs",
            "let other = tokio::spawn(crate::task::handle_task_update(",
            "a test update that waits on the supersede's locks",
        ),
        (
            "src/server/tests/task_supersede.rs",
            "let moves = tokio::spawn(async move {",
            "a test parent move that waits on the supersede's locks",
        ),
        (
            "src/server/tests/task_supersede.rs",
            "let supersede = tokio::spawn(handle_supersede_memory(",
            "a test supersede held during its embed",
        ),
        (
            "src/server/tests/task_supersede.rs",
            "let claim = tokio::spawn(claim_as(store.clone(), id.clone(), \"ses_b\"));",
            "a test claim made while the supersede embeds",
        ),
        (
            "src/server/tests/task_supersede.rs",
            "let supersede = tokio::spawn(handle_supersede_memory(",
            "a test supersede held at a gate",
        ),
        (
            "src/server/tests/task_supersede.rs",
            "let supersede = tokio::spawn(handle_supersede_memory(",
            "a test supersede held at a gate",
        ),
        (
            "src/server/tests/task_supersede.rs",
            "let slow = tokio::spawn(handle_supersede_memory(",
            "a test supersede slowed at a gate",
        ),
        (
            "src/task/tests/replacement_tests.rs",
            "let complete = tokio::spawn(async move {",
            "a test completion held at the precheck seam while a supersede lands",
        ),
        (
            "src/task/tests/ruling_nudge_tests.rs",
            "std::thread::spawn(move || {",
            "a test thread with its own runtime, to show hooks stay per runtime",
        ),
        (
            "src/task/tests/ruling_nudge_tests.rs",
            "tokio::spawn(async move {",
            "a test double that clears its busy flag after a delay",
        ),
    ];

/// Child modules a file declares as `#[cfg(test)] mod name;`. Their files are
/// test code as a whole, so the spawn scan must not read them as production
/// (it only knows how to skip test modules that are written inline).
fn cfg_test_child_modules(text: &str) -> std::collections::BTreeSet<String> {
    let mut modules = std::collections::BTreeSet::new();
    let mut cfg_test = false;
    // Only top-level declarations count: a `#[cfg(test)] mod x;` nested in an
    // inline module names a different file.
    let mut depth: i64 = 0;
    for line in mask_source(text) {
        let code = line.trim();
        if depth == 0 {
            if code == "#[cfg(test)]" {
                cfg_test = true;
            } else if cfg_test {
                if let Some(name) = code
                    .strip_prefix("pub(crate) mod ")
                    .or_else(|| code.strip_prefix("pub mod "))
                    .or_else(|| code.strip_prefix("mod "))
                    .and_then(|rest| rest.strip_suffix(';'))
                {
                    modules.insert(name.to_string());
                    cfg_test = false;
                } else if code.is_empty() || (code.starts_with("#[") && code.ends_with(']')) {
                    // A blank line or an attribute-only line keeps the flag. An
                    // attribute followed by an item on the same line does not.
                } else {
                    cfg_test = false;
                }
            }
        }
        depth += code.matches('{').count() as i64 - code.matches('}').count() as i64;
    }
    modules
}

/// Whether the spawn scan reads a file below `src/store/ladybug` as
/// production. `rel` is the path below that directory with the `.rs` suffix
/// removed and separators normalized to `/`. A `#[cfg(test)] mod name;`
/// child is test code as a whole, so its own file and anything under its
/// directory are skipped; a production child is still read.
fn is_test_child_source(rel: &str, test_children: &std::collections::BTreeSet<String>) -> bool {
    rel.split('/')
        .next()
        .is_some_and(|first| test_children.contains(first))
}

#[test]
fn cfg_test_child_modules_are_found_and_production_ones_are_not() {
    let text = "/// docs\n#[cfg(test)]\n#[allow(dead_code)]\npub(crate) mod probe;\n\
                #[cfg(test)]\nmod tests;\nmod production;\n#[cfg(not(test))]\nmod gated;\n\
                // #[cfg(test)]\n// mod commented;\n\
                const S: &str = \"#[cfg(test)]\\nmod stringy;\";\n";
    let found = cfg_test_child_modules(text);
    let expected: std::collections::BTreeSet<String> = ["probe", "tests"]
        .iter()
        .map(|name| name.to_string())
        .collect();
    assert_eq!(found, expected);
    assert!(cfg_test_child_modules("mod tests {\n}\n").is_empty());

    // An attribute that shares its line with an item resets the flag.
    let reset = "#[cfg(test)]\n#[allow(x)] fn f() {}\nmod worker;\n";
    assert!(cfg_test_child_modules(reset).is_empty());
    // A nested declaration names a different file.
    let nested = "mod inline {\n    #[cfg(test)]\n    mod worker;\n}\n";
    assert!(cfg_test_child_modules(nested).is_empty());
    // `pub mod` and a blank line between the attribute and the module count.
    let public = "#[cfg(test)]\n\npub mod probe;\n";
    assert!(cfg_test_child_modules(public).contains("probe"));
}

/// Item 4.2 of the M5.0 preparation design: a `#[cfg(test)] mod name;` child is
/// test code as a whole, so the spawn scan reads neither its own file nor
/// anything under its directory, while a production child is still read. `rel`
/// is a path below `src/store/ladybug` with the `.rs` suffix removed.
#[test]
fn nested_files_of_test_modules_are_not_read_as_production() {
    let children = cfg_test_child_modules("#[cfg(test)]\nmod tests;\nmod migration;\n");
    // The module's own file, which the walk already skips today.
    assert!(is_test_child_source("tests", &children));
    // Anything under its directory, which the walk reads as production today,
    // so the probe file M5.1 creates would be reported as an unlisted spawn.
    assert!(is_test_child_source("tests/turn/x", &children));
    assert!(is_test_child_source("tests/turn/busy_reads", &children));
    // A production child is still scanned, its own file and anything below it.
    assert!(!is_test_child_source("migration", &children));
    assert!(!is_test_child_source("migration/step", &children));
    assert!(!is_test_child_source("vector_store", &children));
    assert!(!is_test_child_source("vector_store/export", &children));
    // A sibling that only shares the prefix is not the child.
    assert!(!is_test_child_source("tests_helper", &children));
    assert!(!is_test_child_source("tests_helper/inner", &children));

    // The real root declares `tests` and `migration`, the two cases the walk
    // must separate once M5.1 creates `src/store/ladybug/tests/`.
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/store/ladybug.rs");
    let root = std::fs::read_to_string(root).expect("read the store root");
    let real = cfg_test_child_modules(&root);
    assert!(real.contains("tests"), "{real:?}");
    assert!(!real.contains("migration"), "{real:?}");
    assert!(is_test_child_source("tests/turn/x", &real));
    assert!(!is_test_child_source("migration/step", &real));
}

/// Every spawn in production code names its store caller, or is listed
/// above. A new one that does neither would hold the store `untagged`.
#[test]
fn every_spawned_task_names_its_store_caller() {
    fn rust_files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        for entry in std::fs::read_dir(dir).expect("read a source folder") {
            let path = entry.expect("a source entry").path();
            if path.is_dir() {
                rust_files(&path, out);
            } else if path.extension().is_some_and(|e| e == "rs") {
                out.push(path);
            }
        }
    }
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    rust_files(&root.join("src"), &mut files);
    let ladybug_root =
        std::fs::read_to_string(root.join("src/store/ladybug.rs")).expect("read the store root");
    let test_children = cfg_test_child_modules(&ladybug_root);
    let mut found = std::collections::BTreeMap::<String, Vec<(usize, String)>>::new();
    for file in files {
        let child_stem = file
            .strip_prefix(root.join("src/store/ladybug"))
            .ok()
            .and_then(|rest| rest.to_str())
            .and_then(|rest| rest.strip_suffix(".rs"))
            .map(|stem| stem.replace('\\', "/"));
        if child_stem.is_some_and(|stem| is_test_child_source(&stem, &test_children)) {
            continue;
        }
        let text = std::fs::read_to_string(&file).expect("read a source file");
        let masked = mask_source(&text);
        for (line_no, code) in spawn_sites(&text) {
            let i = line_no - 1;
            // rustfmt breaks after the parenthesis when the call is long.
            let next = if code.ends_with('(') { i + 2 } else { i + 1 };
            let named = masked[i..masked.len().min(next)].iter().any(|l| {
                ["as_current_caller(", "in_background("]
                    .iter()
                    .any(|f| l.contains(f))
            });
            if !named {
                let rel = file.strip_prefix(root).expect("under the root");
                let rel = rel.to_string_lossy().replace('\\', "/");
                found.entry(rel).or_default().push((line_no, code));
            }
        }
    }
    let listed: Vec<(&str, &str)> = SPAWNS_WITHOUT_STORE
        .iter()
        .map(|(file, site, _)| (*file, *site))
        .collect();
    let (unlisted, stale) = unlisted_spawns(&found, &listed);
    assert!(
        unlisted.is_empty() && stale.is_empty(),
        "wrap store work in as_current_caller or in_background, or list it \
             in SPAWNS_WITHOUT_STORE.\nUnlisted spawns: {unlisted:#?}\n\
             Listed but no longer present: {stale:#?}"
    );
}

/// Pairs each found spawn with an allowlist entry of the same file and
/// source line, consuming each entry once. Returns the spawns nothing
/// listed, and the entries no spawn used.
fn unlisted_spawns(
    found: &std::collections::BTreeMap<String, Vec<(usize, String)>>,
    listed: &[(&str, &str)],
) -> (Vec<String>, Vec<(String, String)>) {
    let mut listed: Vec<(&str, &str)> = listed.to_vec();
    let mut unlisted = Vec::new();
    for (file, sites) in found {
        for (line, site) in sites {
            match listed
                .iter()
                .position(|(listed_file, listed_site)| listed_file == file && listed_site == site)
            {
                Some(at) => {
                    listed.remove(at);
                }
                None => unlisted.push(format!("{file}:{line}: {site}")),
            }
        }
    }
    let stale = listed
        .into_iter()
        .map(|(file, site)| (file.to_string(), site.to_string()))
        .collect();
    (unlisted, stale)
}

/// Issue #815: a per-file count let one unnamed spawn stand in for
/// another, so each site is matched by its source line.
#[test]
fn one_unnamed_spawn_cannot_stand_in_for_another() {
    let mut found = std::collections::BTreeMap::new();
    found.insert(
        "src/task/mod.rs".to_string(),
        vec![(
            356,
            "let mut embed_handle = tokio::spawn(async move { emb2.embed(&note_owned).await });"
                .to_string(),
        )],
    );
    let listed = [(
        "src/task/mod.rs",
        "tokio::spawn(async move { persist(&root).await });",
    )];
    let (unlisted, stale) = unlisted_spawns(&found, &listed);
    assert_eq!(unlisted.len(), 1, "the new spawn is not the listed one");
    assert_eq!(stale.len(), 1, "the listed spawn is gone");
}

/// The unlisted spawns of one synthetic source, with nothing allowlisted.
fn unlisted_in(text: &str) -> Vec<String> {
    let mut found = std::collections::BTreeMap::new();
    found.insert("src/example.rs".to_string(), spawn_sites(text));
    unlisted_spawns(&found, &[]).0
}

/// Issue #815: blocking-pool and plain thread spawns were invisible, so a
/// store-using one could go unnamed.
#[test]
fn the_spawn_scan_sees_blocking_and_thread_spawns() {
    assert_eq!(
        unlisted_in(
            "fn f(store: &Store) {\n    tokio::task::spawn_blocking(move || store.read());\n}"
        )
        .len(),
        1
    );
    assert_eq!(
        unlisted_in("fn f(store: &Store) {\n    std::thread::spawn(move || store.read());\n}")
            .len(),
        1
    );
    assert!(is_spawn_call(
        "tokio::task::spawn_blocking(move || store.read());"
    ));
    assert!(is_spawn_call(
        "std::thread::spawn(move || store.read_for_test());"
    ));
    assert!(is_spawn_call("let task = tokio::spawn(work());"));
    assert!(is_spawn_call(
        "let task = handles.spawn(async move { work().await });"
    ));
    // A process spawn is not a task.
    assert!(!is_spawn_call("let child = Command::new(\"git\").spawn();"));
    assert!(!is_spawn_call("let child = cmd.spawn().expect(\"runs\");"));
    assert!(!is_spawn_call("respawning the scanner"));
    // A function named spawn is a definition, not a call site.
    assert!(!is_spawn_call("pub fn spawn(worker: Worker) -> Handle {"));
}

/// Issue #815: a production module at column 0 is not test code; only a
/// `cfg` that holds under test makes a module test-only.
#[test]
fn the_spawn_scan_reads_production_modules_and_skips_test_ones() {
    let text = "\
pub mod community_inner {
    pub async fn detect() {
        tokio::task::spawn_blocking(move || detect_communities());
    }
}

#[cfg(test)]
// A multi-line attribute between the cfg and its module.
#[allow(clippy::await_holding_lock)]
mod tests {
    #[test]
    fn detects() {
        tokio::spawn(async { });
    }
}

#[cfg(all(test, unix))]
mod unix_tests {
    fn helper() {
        std::thread::spawn(|| { });
    }
}

fn production_again() {
    tokio::spawn(async { });
}
";
    let sites = spawn_sites(text);
    assert_eq!(
        sites,
        vec![
            (
                3,
                "tokio::task::spawn_blocking(move || detect_communities());".to_string()
            ),
            (25, "tokio::spawn(async { });".to_string()),
        ],
        "{sites:#?}"
    );
    // Both are unlisted with nothing allowlisted: the spawn inside the
    // production module counts, the ones in test modules do not.
    let unlisted = unlisted_in(text);
    assert_eq!(unlisted.len(), 2, "{unlisted:#?}");
    assert!(
        unlisted[0].starts_with("src/example.rs:3: "),
        "{unlisted:#?}"
    );
}

#[tokio::test]
async fn a_blank_namespace_counts_as_none() {
    for blank in ["", "  "] {
        let seen = with_store_caller("mcp:x".to_string(), Some(blank.to_string()), async {
            current_store_caller()
        })
        .await;
        assert_eq!(seen, caller("mcp:x", None), "{blank:?}");
    }
}

#[test]
fn annotating_an_ordinary_error_changes_nothing() {
    let slot = slot();
    let mut err = anyhow::anyhow!("plain failure");
    annotate_store_busy(&mut err, &slot, None, None);
    assert_eq!(err.to_string(), "plain failure");
}

#[tokio::test]
async fn a_reader_behind_a_held_turn_hears_who_holds_it() {
    let _busy_count = READ_TURNS_BUSY_TEST_LOCK.lock().await;
    let store = holder_test_store().await;
    let held = with_store_caller(
        "mcp:neurostrata_context_plan".to_string(),
        Some("alpha".to_string()),
        store.acquire_write_turn_within(
            "holding for a test",
            Duration::from_secs(5),
            std::panic::Location::caller(),
        ),
    )
    .await
    .expect("turn is free");

    let read_as = |namespace: &'static str| {
        with_store_caller(
            "mcp:neurostrata_search_memory".to_string(),
            Some(namespace.to_string()),
            store.read_with_turn_within("reading for a test", Duration::from_millis(50), |_conn| {
                Ok(())
            }),
        )
    };

    let err = read_as("alpha").await.expect_err("the turn is held");
    let text = store_busy_message(&err).expect("busy");
    assert!(
        text.contains("Turn held by holding for a test at "),
        "{text}"
    );
    assert!(
        text.contains("(mcp:neurostrata_context_plan ns=alpha)"),
        "{text}"
    );

    let err = read_as("beta").await.expect_err("the turn is held");
    let text = store_busy_message(&err).expect("busy");
    assert!(
        text.contains("(mcp:neurostrata_context_plan, another namespace)"),
        "{text}"
    );
    assert!(!text.contains("alpha"), "{text}");

    drop(held);
    assert!(described(&store.turn_holder).is_none());
}

#[tokio::test]
async fn a_writer_queued_behind_a_held_turn_hears_who_holds_it() {
    let store = holder_test_store().await;
    let held = with_store_caller(
        "http:/ingest".to_string(),
        None,
        store.acquire_write_turn_within(
            "holding for a test",
            Duration::from_secs(5),
            std::panic::Location::caller(),
        ),
    )
    .await
    .expect("turn is free");

    let err = store
        .write_with_deadline("writing for a test", |_conn| Ok(()))
        .await
        .expect_err("the turn is held");
    let text = store_busy_message(&err).expect("busy");
    assert!(
        text.contains("Turn held by holding for a test at "),
        "{text}"
    );
    assert!(text.contains("(http:/ingest)"), "{text}");
    drop(held);
}

/// A write that got the turn and then ran out of time holds the turn
/// itself; its busy error must not name itself as the holder.
#[tokio::test]
async fn a_write_that_times_out_holding_the_turn_does_not_name_itself() {
    let store = holder_test_store().await;
    let err = with_store_caller(
        "mcp:slow_write".to_string(),
        None,
        store.write_with_deadline_admitted(
            "a slow write",
            None,
            false,
            Duration::from_millis(50),
            std::panic::Location::caller(),
            |_conn| {
                std::thread::sleep(Duration::from_millis(400));
                Ok(())
            },
        ),
    )
    .await
    .expect_err("the statement outlives its budget");
    let text = store_busy_message(&err).expect("busy");
    assert!(text.contains("a slow write did not finish"), "{text}");
    assert!(!text.contains("Turn held by"), "{text}");

    // Let the statement finish so the turn is free before cleanup.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while Arc::clone(&store.write_lock).try_lock_owned().is_err() {
        assert!(std::time::Instant::now() < deadline, "turn never released");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn the_mark_outlives_a_caller_that_stops_waiting() {
    let store = holder_test_store().await;
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
    let site = std::panic::Location::caller();
    let read = with_store_caller(
        "mcp:slow".to_string(),
        None,
        store.read_with_turn_within_at("a slow read", Duration::from_secs(5), site, move |_| {
            let _ = started_tx.send(());
            let _ = release_rx.recv_timeout(Duration::from_secs(30));
            Ok(())
        }),
    );
    // The caller gives up while the statement is still running.
    let gave_up = tokio::time::timeout(Duration::from_millis(200), async {
        tokio::pin!(read);
        tokio::select! {
            _ = &mut read => panic!("the read must still be blocked"),
            _ = tokio::time::sleep(Duration::from_secs(10)) => {}
        }
    })
    .await;
    assert!(gave_up.is_err(), "the outer timeout fired");
    started_rx.await.expect("the statement started");

    let text = described(&store.turn_holder).expect("still held by the running statement");
    assert!(text.starts_with("a slow read at "), "{text}");
    assert!(text.contains("(mcp:slow)"), "{text}");

    release_tx.send(()).expect("release the statement");
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while described(&store.turn_holder).is_some() {
        assert!(
            std::time::Instant::now() < deadline,
            "the slot was never cleared"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // The slot clears just before the turn guard drops, so the turn follows shortly.
    while Arc::clone(&store.write_lock).try_lock_owned().is_err() {
        assert!(
            std::time::Instant::now() < deadline,
            "the turn was never released"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}
