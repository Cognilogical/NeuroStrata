# 754 RtE title-refresh Implementation Plan

> **Historical record.** This plan was executed and its PR merged. The shipped code
> and tests are authoritative; the snippets below are kept for provenance, and the
> embedded test snippet was corrected to match what actually shipped.

> **For agentic workers:** REQUIRED: use superpowers:subagent-driven-development (if subagents available) or superpowers:executing-plans to implement this plan. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Refresh `related_rulings_already_delivered` markers with the current ruling `title` (and keep refreshed `task_status`) without changing delivery key or resending the ruling note.

**Architecture:** One-field marker extension in `leave_out_delivered_rulings` (`src/task/mod.rs`) + schema/doc text updates (`src/server.rs`, `docs/features-api/mcp-and-http-api.md`). Identity remains `delivery_key("ruling:{task_id}@{at}", note)`; only the omission marker payload gains `title`.

**Tech Stack:** Rust, tokio tests (inline in `src/task/mod.rs`), NeuroStrata task_get delivery ledger.

**Constraints (binding):**

- Work ONLY in a dedicated feature worktree on a dedicated branch, based on the then-current official `main`.
- Graph-First before editing non-listed files: `tools.neurostrata.neurostrata_memories_for_file` / `neurostrata_search_memory` as needed.
- One cargo at a time: `CARGO_BUILD_JOBS=1 TMPDIR=/var/tmp CARGO_TARGET_DIR=<cargo-target-dir> ...`
- No `--all-targets`. No `scripts/check-staged-quality.sh`.
- Touching `src/server.rs` REQUIRES `docs/features-api/mcp-and-http-api.md` in the same commit.
- No `src/main.rs`. No `formal_kernel/` or Lean change.
- Commits go through the repository hooks with `Refs #746`/`Refs #743`; push through the pre-push gate.
- No `#[ignore]`, stubs, skipped tests, weakened assertions, deferrals.

---

### Task 1: RED — add failing title-refresh test

**Files:**

- Modify: `src/task/mod.rs` (test module, near `task_get_sends_a_related_ruling_once_per_context`)

- [ ] **Step 1: Write the failing test**

Add an inline tokio test:

```rust
/// A ruling omitted as already-delivered refreshes its current title/status in
/// the marker but does not resend the note (delivery key is unchanged).
#[tokio::test]
async fn task_get_refreshes_delivered_ruling_marker_title_without_resending() {
    let store = store_with_namespace("MyProj").await;
    let label = json!({ "labels": ["y"] });
    let a = create_related_task(&store, "original title", label.clone()).await;
    let b = create_related_task(&store, "reader", label).await;
    add_dated_note(&store, &a, SLOW_CI_RULING, 1).await;
    let ledger = crate::context::delivered::DeliveredLedger::default();
    let scope = crate::context::delivered::SessionScope::new("MyProj", "s1", None);
    ledger.begin_session_epoch(&scope, crate::context::delivered::EpochStart::Startup);
    let read = |ledger: crate::context::delivered::DeliveredLedger,
                store: Arc<dyn VectorStore>| {
        let b = b.clone();
        async move {
            let reply = task_get_with_delivery(
                json!({ "id": b, "namespace": "MyProj", "session_id": "s1" }),
                store,
                &ledger,
            )
            .await;
            serde_json::from_str::<Value>(&reply).expect(&reply)
        }
    };

    // First delivery: full ruling present.
    let first = read(ledger.clone(), store.clone()).await;
    assert_eq!(ruling_notes(&first), [SLOW_CI_RULING], "{first}");
    assert_eq!(
        first["related_rulings"][0]["title"],
        json!("original title")
    );
    assert!(
        first.get("related_rulings_already_delivered").is_none(),
        "{first}"
    );

    // Rename source task (rename surface); delivery key must not change.
    let rename = handle_task_update(
        json!({
            "id": a,
            "namespace": "MyProj",
            "title": "renamed title",
            "session_id": "ses_a"
        }),
        emb(),
        store.clone(),
    )
    .await;
    assert!(!rename.starts_with("ERROR"), "{rename}");

    // Same context: ruling is omitted (not resent) but marker carries current title.
    let again = read(ledger.clone(), store.clone()).await;
    assert!(
        ruling_notes(&again).is_empty(),
        "note must not be resent: {again}"
    );
    let held = &again["related_rulings_already_delivered"];
    assert_eq!(held[0]["task_id"], json!(a), "{again}");
    assert_eq!(held[0]["title"], json!("renamed title"), "{again}");
    assert_eq!(held[0]["task_status"], json!("open"), "{again}");
    assert!(held[0]["at"].is_string(), "{again}");
    let note = again["related_rulings_already_delivered_note"].as_str();
    assert!(note.unwrap().contains("include_history: true"), "{again}");
}
```

(Place near other ruling-delivery tests; reuse existing helpers already in module.)

- [ ] **Step 2: Add non-repeated-rulings-unaffected test**

```rust
/// A non-repeated ruling (new context) is delivered in full, including title.
#[tokio::test]
async fn task_get_delivers_non_repeated_ruling_with_title() {
    let store = store_with_namespace("MyProj").await;
    let label = json!({ "labels": ["y"] });
    let a = create_related_task(&store, "titled ruling source", label.clone()).await;
    let b = create_related_task(&store, "reader", label).await;
    add_dated_note(&store, &a, SLOW_CI_RULING, 1).await;
    let ledger = crate::context::delivered::DeliveredLedger::default();
    // No session scope recorded for this session => nothing omitted.
    let reply: Value = serde_json::from_str(
        &task_get_with_delivery(
            json!({ "id": b, "namespace": "MyProj", "session_id": "fresh" }),
            store,
            &ledger,
        )
        .await,
    )
    .unwrap();
    assert_eq!(ruling_notes(&reply), [SLOW_CI_RULING], "{reply}");
    assert_eq!(
        reply["related_rulings"][0]["title"],
        json!("titled ruling source")
    );
    assert!(
        reply.get("related_rulings_already_delivered").is_none(),
        "{reply}"
    );
}
```

- [ ] **Step 3: Run RED**

Run:

```bash
cd <feature-worktree>
CARGO_BUILD_JOBS=1 TMPDIR=/var/tmp CARGO_TARGET_DIR=<cargo-target-dir> cargo test --bin neurostrata-mcp task_get_refreshes_delivered_ruling_marker_title_without_resending -- --nocapture
```

Expected: FAIL (marker missing `title`).

- [ ] **Step 4: Confirm existing status test still green**

Run:

```bash
CARGO_BUILD_JOBS=1 TMPDIR=/var/tmp CARGO_TARGET_DIR=<cargo-target-dir> cargo test --bin neurostrata-mcp related_rulings_skip_archived_and_blank_labels_and_read_integer_stamps -- --nocapture
```

Expected: PASS.

### Task 2: GREEN — add title to omission marker

**Files:**

- Modify: `src/task/mod.rs` (`leave_out_delivered_rulings` doc + marker construction)
- Modify: `src/server.rs` (`neurostrata_task_get` at `:793`, description at `:794`) (neurostrata-ouqa)
- Modify: `docs/features-api/mcp-and-http-api.md` (`neurostrata_task_get` bullet)

- [ ] **Step 1: Update `leave_out_delivered_rulings`**

In `src/task/mod.rs`:

- Update doc comment (lines ~2420-2425) to state marker is `{task_id, title, task_status, at}` (current title and task_status refreshed each time).
- Change marker construction:

```rust
reply["related_rulings_already_delivered"] = left_out
    .into_iter()
    // Title and status are sent each time: both can change after the ruling was.
    .map(|(r, _)| {
        json!({
            "task_id": r["task_id"],
            "title": r["title"],
            "task_status": r["task_status"],
            "at": r["at"]
        })
    })
    .collect();
```

Do NOT touch `DeliveryItem.id` / `delivery_key` / note content.

- [ ] **Step 2: Update server.rs tool description**

In `src/server.rs` `neurostrata_task_get` description (`:794`, tool at `:793`), change marker text to: (neurostrata-ouqa)
`named in related_rulings_already_delivered as {task_id, title, task_status, at} (current title and task_status refreshed; note not resent)`

- [ ] **Step 3: Update docs/features-api/mcp-and-http-api.md**

In the `neurostrata_task_get` bullet, change marker shape to:
`later replies leave it out and name it in related_rulings_already_delivered as {task_id, title, task_status, at} (current title and task_status refreshed; the ruling note is not resent), with a related_rulings_already_delivered_note ...`

- [ ] **Step 4: Run GREEN focused**

Run:

```bash
CARGO_BUILD_JOBS=1 TMPDIR=/var/tmp CARGO_TARGET_DIR=<cargo-target-dir> cargo test --bin neurostrata-mcp task_get_refreshes_delivered_ruling_marker_title_without_resending -- --nocapture
CARGO_BUILD_JOBS=1 TMPDIR=/var/tmp CARGO_TARGET_DIR=<cargo-target-dir> cargo test --bin neurostrata-mcp task_get_delivers_non_repeated_ruling_with_title -- --nocapture
```

Expected: PASS.

### Task 3: Verify (fmt + focused + full)

**Files:** none (verification only)

- [ ] **Step 1: fmt check**

Run:

```bash
CARGO_BUILD_JOBS=1 TMPDIR=/var/tmp CARGO_TARGET_DIR=<cargo-target-dir> cargo fmt --check
```

Expected: exit 0.

- [ ] **Step 2: Focused ruling tests**

Run:

```bash
CARGO_BUILD_JOBS=1 TMPDIR=/var/tmp CARGO_TARGET_DIR=<cargo-target-dir> cargo test --bin neurostrata-mcp related_rulings -- --nocapture
```

Expected: PASS (covers existing delivered-once/status cases).

- [ ] **Step 3: Full bin tests**

Run:

```bash
CARGO_BUILD_JOBS=1 TMPDIR=/var/tmp CARGO_TARGET_DIR=<cargo-target-dir> cargo test --bin neurostrata-mcp -- --nocapture
```

Expected: PASS, 0 failures.

- [ ] **Step 4: Record evidence**

Capture pass counts / exit codes for PR body / gate receipt.

### Task 4: Commit, push, PR handoff (parent/owner flow)

**Files:** `src/task/mod.rs`, `src/server.rs`, `docs/features-api/mcp-and-http-api.md` (same commit; server.rs touch requires doc co-change)

- [ ] **Step 1: Commit**

```bash
cd <feature-worktree>
git add src/task/mod.rs src/server.rs docs/features-api/mcp-and-http-api.md
git commit -m "task_get: refresh delivered ruling marker title

Refs #746
Refs #743"
```

- [ ] **Step 2: Push**

```bash
git push -u origin <feature-branch>
```

(Do NOT push to the PR #754 branch.)

- [ ] **Step 3: Open follow-on PR (parent agent / owner flow)**

Target official `main` (`Cognilogical/NeuroStrata`), head from this feature branch. Body: `Refs #746` / `Refs #743`; note the dependency on PR #754; include RED/GREEN + test evidence + gate-receipt at head; state marker is `{task_id, title, task_status, at}`, delivery key unchanged, note not resent.

- [ ] **Step 4: Exit criteria**

Checker-free PASS, CI green, zero unresolved threads, gate-receipt at head, owner merges. No stubs/deferrals.
