# Capture by Wording Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Five surfaces an agent reads say, in one wording, that a lasting instruction the user gives directly is saved as a rule in the same turn.

**Architecture:** Two Rust constants hold the text, a long paragraph and a short form. The add_memory tool description, the snapshot digest and the installed AGENTS.md template are built from them. The repository's AGENTS.md and the embedded skill are written by hand and checked against them by a drift test. No behavior change.

**Tech Stack:** Rust (`src/task/mod.rs`, `src/server.rs`), Markdown.

**Spec:** `docs/superpowers/specs/2026-12-29-capture-pending-rule-design.md` (revision 14; the user approved the wording-only design and the split, 30 Dec 2026). Measurement is task neurostrata-yeph, not this plan.

## Global Constraints

- Paragraph, word for word, as one line: `**The user's lasting instructions.** When the user tells you directly a preference, rule, workflow or constraint meant to hold beyond the current task ("always…", "never…", "from now on…", or a correction of how you work), save it in the same turn as a `rule` with `neurostrata_add_memory`, keeping its meaning and the user's reason, or supersede the stored rule it changes with `neurostrata_supersede_memory`. Don't save one-off requests, choices, approvals or questions as rules.`
- Short form, word for word: `Save lasting instructions the user gives you directly (always, never, from now on, a correction of how you work) as a rule in the same turn, with their meaning and reason, or supersede the rule they change; don't save one-off requests, choices, approvals or questions as rules.`
- Existing guidance stays. "When a user tells the agent" in AGENTS.md and section 4 "Memory, Knowledge Base" in the template are unchanged.
- No hook, daemon call, detector, new MCP tool or installer change. The `neurostrata_supersede_memory` description is unchanged.
- Repository text says "the user", never "the owner".
- Builds and tests run only through `bash C:/dev/projects/NeuroStrata-builds/run-locked-test.sh <repo> ignored <log> --bin neurostrata-mcp -- <filters>`; never run `scripts/check-staged-quality.sh`.
- Upstream: issue first (## Problem / ## Proposed fix / ## Acceptance criteria), then a PR from main with `Closes #N` and ### Problem / ### Changes / ### Verification.

## Review Focus

- **The add_memory description's contract:** it must still start with "Store a domain fact, knowledge-base entry" and keep "Task recognition:". Task 1's test keeps both.
- **The snapshot's first line** stays "Zero-Action Start: claim or create a task before editing." (existing tests around `src/task/mod.rs:42836,42942`). Task 1 asserts it.
- **Misplaced text:** text that appears once but in the wrong place. Tasks 1 and 2 assert adjacency to named anchors, not only counts.
- **Hand edits forking the wording:** Task 2's drift test fails if AGENTS.md or SKILL.md stop matching the constant.
- **Installs that copy the skill:** the Claude Code and OpenCode skill copies are refreshed by the existing installer. Task 3's smoke test confirms each harness gets the new text.

---

### Task 1: Short form in the tool description and the snapshot digest

**Files:**
- Modify: `src/task/mod.rs` (new constant beside `snapshot_prefix`, line ~14782; digest line ~14815)
- Modify: `src/server.rs` (`mcp_tools_list_result`, the `neurostrata_add_memory` entry, line ~2776)
- Modify: `docs/features-api/mcp-and-http-api.md` (the `neurostrata_add_memory` entry gets the short form)
- Test: `src/server.rs` (existing description test around line 30404), `src/task/mod.rs` tests

**Interfaces:**
- Produces: `pub const LASTING_INSTRUCTIONS_SHORT: &str` in `src/task/mod.rs`.

- [ ] **Step 1: Write the failing tests**

In the existing description test in `src/server.rs`, add:

```rust
let first = "Store a domain fact, knowledge-base entry, architectural rule, project pattern, procedure, or task insight.";
assert!(
    add.starts_with(&format!("{first} {}", crate::task::LASTING_INSTRUCTIONS_SHORT)),
    "short form right after the first sentence: {add}"
);
assert_eq!(add.matches(crate::task::LASTING_INSTRUCTIONS_SHORT).count(), 1, "{add}");
```

New test in `src/task/mod.rs`:

```rust
#[test]
fn snapshot_prefix_carries_the_lasting_instructions_line_once() {
    let prefix = snapshot_prefix(&[]);
    assert!(prefix.starts_with("Zero-Action Start: claim or create a task before editing."));
    assert_eq!(prefix.matches(LASTING_INSTRUCTIONS_SHORT).count(), 1, "{prefix}");
    let lines: Vec<&str> = prefix.lines().collect();
    let at = lines.iter().position(|l| l.starts_with("General-Purpose Project Memory:")).unwrap();
    assert_eq!(lines[at + 1], LASTING_INSTRUCTIONS_SHORT, "{prefix}");
}
```

- [ ] **Step 2: Run them to verify they fail**

Run: `bash C:/dev/projects/NeuroStrata-builds/run-locked-test.sh C:/dev/projects/NeuroStrata-kzui ignored C:/dev/projects/NeuroStrata-builds/logs/kzui-t1.log --bin neurostrata-mcp -- lasting_instructions memory_writing_tools_ask_for_one_topic_without_status`
Expected: compile error, `LASTING_INSTRUCTIONS_SHORT` not found.

- [ ] **Step 3: Implement**

Add the constant. In `snapshot_prefix`, push the constant and `\n` right after the "General-Purpose Project Memory" line. In `mcp_tools_list_result`, build the add_memory description with `format!`, putting the constant (one space each side) right after the first sentence. Add the short form to the add_memory entry in the API doc.

- [ ] **Step 4: Run the tests to verify they pass**

Same command. Expected: PASS, with the existing assertions in that test still passing.

- [ ] **Step 5: Commit**

```bash
git add src/task/mod.rs src/server.rs docs/features-api/mcp-and-http-api.md
git commit -m "feat(memory): tool text and snapshot ask agents to save the user's lasting instructions as rules"
```

### Task 2: Paragraph in the template, AGENTS.md and the skill

**Files:**
- Modify: `src/task/mod.rs` (`agents_template`, line ~14853, section "## 4. Memory, Knowledge Base & Automatic Graph-First Propagation")
- Modify: `AGENTS.md` (section 3: a new bullet as the first non-blank line after the paragraph that contains "When a user tells the agent")
- Modify: `.agents/skills/neurostrata/SKILL.md` (section 4: a new bullet as the first non-blank line after the "Pointer-Wiki Engrams & Anchors" bullet)
- Test: `src/task/mod.rs` tests

**Interfaces:**
- Produces: `pub const LASTING_INSTRUCTIONS_PARAGRAPH: &str` in `src/task/mod.rs` (without a leading `- `).

- [ ] **Step 1: Write the failing tests**

```rust
#[test]
fn the_agents_template_carries_the_lasting_instructions_paragraph_in_section_four() {
    let text = agents_template("probe");
    let bullet = format!("- {LASTING_INSTRUCTIONS_PARAGRAPH}");
    assert_eq!(text.matches(LASTING_INSTRUCTIONS_PARAGRAPH).count(), 1, "{text}");
    let four = text.find("## 4. Memory, Knowledge Base").unwrap();
    let five = text.find("## 5.").unwrap();
    let at = text.find(&bullet).unwrap();
    assert!(four < at && at < five, "{text}");
}

#[test]
fn authored_files_carry_the_lasting_instructions_paragraph_after_their_anchor() {
    let bullet = format!("- {LASTING_INSTRUCTIONS_PARAGRAPH}");
    for (name, text, anchor) in [
        ("AGENTS.md", include_str!("../../AGENTS.md"), "When a user tells the agent"),
        (
            "SKILL.md",
            include_str!("../../.agents/skills/neurostrata/SKILL.md"),
            "- **Pointer-Wiki Engrams & Anchors:**",
        ),
    ] {
        assert_eq!(text.matches(LASTING_INSTRUCTIONS_PARAGRAPH).count(), 1, "{name}");
        let lines: Vec<&str> = text.lines().collect();
        let at = lines.iter().position(|l| l.contains(anchor)).unwrap();
        // the first non-blank line after the anchor's line
        let next = lines[at + 1..].iter().find(|l| !l.trim().is_empty()).unwrap();
        assert_eq!(*next, bullet, "{name}");
    }
}
```

- [ ] **Step 2: Run them to verify they fail**

Run: `bash C:/dev/projects/NeuroStrata-builds/run-locked-test.sh C:/dev/projects/NeuroStrata-kzui ignored C:/dev/projects/NeuroStrata-builds/logs/kzui-t2.log --bin neurostrata-mcp -- lasting_instructions_paragraph`
Expected: compile error, `LASTING_INSTRUCTIONS_PARAGRAPH` not found.

- [ ] **Step 3: Implement**

Add the constant. In `agents_template`, add `- {lasting}` as a bullet in section 4, as a named `format!` argument (the text has no braces). Add the same bullet, as one line, at the two places named above.

- [ ] **Step 4: Run the tests to verify they pass**

Same command plus the `harness_plugins` filter, since the embedded skill is copied into installs. Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src/task/mod.rs AGENTS.md .agents/skills/neurostrata/SKILL.md
git commit -m "docs(agents): template, AGENTS.md and skill ask agents to save the user's lasting instructions as rules"
```

### Task 3: Verify, smoke test and hand off

- [ ] **Step 1:** Run the full suite on the box on the branch head (`--no-fail-fast`). Rerun any failures alone, and write the box receipt.
- [ ] **Step 2:** Harness smoke test in Claude Code and OpenCode on a fresh install from this build. Check that the installed skill copy and the snapshot each carry the new text, and that `tools/list` shows the short form in add_memory.
- [ ] **Step 3:** Open a fork PR from main. Wait for fork CI (Windows and macOS ignored) and Codex. Run the pre-upstream panel (`panel.sh prepare <pr> --intent <file>`, then `review`, then `finalize`), and fix each finding with a test.
- [ ] **Step 4:** Draft the issue and the PR body on a private page. Lead with the behavior change, and frame it as stating the tool's own intent. Send the orchestrator the branch, the exact commit, the fork PR, the draft links and the question.
