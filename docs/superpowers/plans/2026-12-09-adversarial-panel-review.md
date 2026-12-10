# Adversarial Panel Review — Plan

**Date:** 2026-12-09
**Worktree:** `/Users/neo/Git-SCM/ns-wt/plan-ci-remediation`, branch `docs/adversarial-panel-review`, based on `cognilogical/main` at `de590095`.
**Task:** `neurostrata-ir42`.
**Targets:** M1 (#455 reconciliation), then M0's merged record, then M2 and M4 as their drafts come due.

**Status at authoring.** PR #546 merged on 2026-12-06, so M0 and the gate are on `main`. The four remediation PRs each merged too (#455, #457, #485, #505), but `main` does not contain any of their heads: #455 is 19 commits ahead and 71 behind `main`, #457 is 17 ahead and 71 behind, and #485 is 10 ahead and 71 behind. §1 follows from that, not from the 2026-12-06 baseline alone.

**Goal:** a repeatable hostile review that finds what single-reviewer and milestone gates miss, without letting invented findings reach a PR.

**Gating model:** the `paperthin-review` skill is reused as an attribution gate around every panel. Applied twice per run: once to the panel's findings, once to the judge's verdict. Nothing is published without a second PASS.

---

## 1. Target selection, corrects the 2026-12-06 plan

The 2026-12-06 plan assumed each remediation PR was open and failing. Each has since
merged, and each merge commit differs from the branch head CI last tested. So "remediate
the failing CI" no longer names a target that exists. What exists is a gap between each
merged PR's stated intent and what is on `main`.

| PR | Branch head | Ahead / behind `main` | Head in `main` |
|---|---|---|---|
| #455 | `049b8d25` | 19 / 71 | no |
| #457 | `28d9c7f9` | 17 / 71 | no |
| #485 | `9ebe75a9` | 10 / 71 | no |
| #505 | `51d19fa2` | — | yes, merged at that head |

The panel for this plan therefore reviews the M1 reconciliation on its branch, not a
merged PR. The M1 packet is the file-level diff of `src/task/mod.rs` against `main`, the
RED and GREEN evidence M1 captured, and the branch head SHA. Reviewing a merged PR would
re-litigate what is already on `main`, which neither gate can act on.

## 2. Why a second skill rather than the vendored panels

Three candidates already exist on disk, and each is blocked here for a concrete reason:

| Candidate | Location | Blocker |
|---|---|---|
| `overseer` v3.2.0 (fork v1) | `~/.agents/aep/.../skills/overseer` | Requires 16 sequential phases with a specific `subagent_type`/`model` contract and an HTML report, none of which map onto this harness. Largest cost is orchestration, not review. |
| `roundtable_review` | `~/.agents/aep/.../skills/roundtable_review` | Assumes `subagent.spawn` in a single turn and a GitHub connector at `/opt/hatch/...`, neither available. |
| `paperthin` | `~/.agents/aep/.../skills/paperthin` | Vendored license and notice only. No SKILL.md in that directory. The paperthin suite under `~/.agents/skills/` does have the individual skills. |

The new skill keeps the parts that work here (isolated seats, verify-then-judge, severity discipline) and borrows the gate from `paperthin-review`, which is already installed, already used in this repo, and already proven by three dispatches on M0.

Attribution: `adversarial-panel-review` is authored against the persona registry and process in `overseer` and `roundtable_review` (both MIT/MIT-compatible forks) and the gate in `paperthin-review`. No verbatim text is copied from a paid or unlicensed source.

---

## Panel topology

```
                  context brief (single, shared)
                              |
       +---------+---------+---------+---------+
       |         |         |         |         |
   Correct   Clean-code  Arch    Req.Challenger     <- parallel, isolated
       |         |         |         |         |
       +---------+---------+---------+---------+
                              |
                    Gate 1: paperthin-attribution
                              |
                     verifiers (P0/P1 only)
                              |
                    optional debate (<= 2 rounds)
                              |
                       Judge (fresh context)
                              |
                    Gate 2: paperthin-attribution
                              |
                        humanizer -> post
```

---

## Milestones (TDD + eval-first)

Every milestone below follows the same loop, so the reviewer can check the loop instead of the prose: write the eval first, capture RED, implement, capture GREEN, then dispatch the gate. Panel runs count as milestones of their own because they produce artifacts that get published.

### P0 — Skill and plan record

- **Artifact:** `paperthin-review` (already merged in PR #546) plus this plan plus `.agents/skills/adversarial-panel-review/SKILL.md`.
- **Eval, run before commit:**
  1. `test -f .agents/skills/adversarial-panel-review/SKILL.md` — exit 0.
  2. `head -1 .agents/skills/adversarial-panel-review/SKILL.md` equals `---`.
  3. `grep -c '^name: ' .agents/skills/adversarial-panel-review/SKILL.md` equals 1 and the value equals the directory name.
  4. `rg -n 'paperthin-attribution' .agents/skills/adversarial-panel-review/SKILL.md` returns at least 2 hits (Gate 1 and Gate 2).
  5. `rg -n 'VERDICT|APPROVE WITH CHANGES|BLOCKED' .agents/skills/adversarial-panel-review/SKILL.md` shows the fixed verdict set.
  6. `ls -1 .agents/skills` lists `adversarial-panel-review` next to `paperthin-review` and `neurostrata`; there is no index README in this tree, so discovery is by directory.
- **RED:** checks 1, 4, 5 and 6 fail before this skill exists.
- **Reviewer:** paperthin-review on this plan and the skill.
- **Exit:** all six checks pass and the reviewer returns PASS.

### P1 — Panel on the M1 reconciliation — first live run

- **Target:** the M1 branch for #455, not the merged PR. The packet is the diff of
  `src/task/mod.rs` against `main`, the RED/GREEN evidence, and the branch head SHA.
- **Eval, before dispatch:**
  1. `git -C <m1-worktree> merge-base --is-ancestor "$(git rev-parse HEAD)" cognilogical/main`
     is irrelevant to review but the branch head SHA is recorded in the packet and is
     the only SHA findings may cite.
  2. The packet contains the eval contract lines M1 pins in the 2026-12-06 plan §6
     (the four `M1` rows: `scan_entry_point` count, `jq -e . eval/registry.json`,
     `cargo test --no-run`, `task::tests`).
  3. Panel artifacts:
     - `panel/m1-report.md` exists, contains a single verdict line drawn from the fixed
       set, and every `P0`/`P1` row carries an epistemic label.
     - `panel/m1-process.md` exists and names the seats that ran plus the gate result
       for each gate.
  4. Both gates PASS, or each `HOLD` finding is resolved or dropped with a reason.
- **RED:** no panel run exists for M1.
- **Reviewer:** paperthin-review over the published report.
- **Exit:** report posted to the M1 PR after humanizer; a human reads the verdict before
  any change is made from it.

### P2 — Panel on the 2026-12-06 plan record (M0)

- **Target:** `docs/superpowers/plans/2026-12-06-ci-failure-remediation.md` as it sits on
  `main`, plus its ledger. The review question is whether the record still describes the
  work after the merges, not whether the original gate passed.
- **Eval:** report exists for target `m0-record`, both gates PASS, verdict from the fixed
  set. Same artifact rules as P1.
- **Scope:** the record and its ledger rows only.
- **Reviewer:** paperthin-review over the report.
- **Exit:** a `REQUEST CHANGES` verdict requires the record to be edited before it is
  re-gated.

### P3 — Repeat for M2 and M4, if the user asks

- Same eval contract as P1 with the target name changed. No new skill or plan changes.
- **Exit:** each target has a report, or the user decides the pattern does not pay for
  that target.

---

## Seats used for this repository

These are the defaults the implementation plan below pins. Change them only by editing this plan.

- **#546 / #457 / #485:** Correctness + Clean-code + Risk + Requirement Challenger.
- **#455 (lost #411 secret funnel):** Correctness + Clean-code + Architecture + Requirement Challenger. Risk is dropped because the change is a merge reconciliation, not a data path.
- **No panel on #505:** gate-receipt passed on its current head; a panel would only re-read what CI already proved.

---

## Execution ordering

1. P0 lands as its own docs PR based on `main` at `de590095`. The push carries the two new files.
2. P1 runs against M1 as soon as M1's branch has a reconciliation diff. If the panel
   returns `REQUEST CHANGES`, M1's draft absorbs the findings before its own gate.
3. P2 runs against the merged 2026-12-06 record, and can run in parallel with M1 because
   they touch different files.
4. M2 and M4 panels are optional and wait for their drafts.

M0–M5 from the 2026-12-06 plan stay intact. This plan adds P-series milestones that run alongside them, not in place of them.

---

## Stop conditions

- Either gate returns `HOLD` or `REJECT`.
- A `VERIFIED` `P0` survives Gate 2.
- A seat's finding asks for a weakened test, a bypassed gate, a force-push, or an unauthorized receipt or push.
- The reviewed head SHA changed since the panel was dispatched.
- The report cannot be humanized without changing what it claims.

---

## What this does not cover

- No implementation. Panels do not write patches.
- No merge decisions. The verdict names readiness. The human still merges.
- No automatic publication. P1 and P2 both stop at the human read.

---

## Decision gates

1. **D1:** approve P0 (skill plus this plan as a docs PR).
2. **D2:** reviewer model for the seats. Pinned by the operator to one open-weight
   model, `SubQ Savant 1.4 Free` (`opencode-go/subq-savant-1.4-free`), for every seat,
   verifier, and judge. One provider throughout, so the shared-bias limit in the
   skill's boundaries applies.
3. **D3:** P1 and P2 reports are posted to their PR. Settled.

**Immediate next action on approval:** run P0's eval commands, capture RED, commit to
`docs/adversarial-panel-review`, open the PR, and dispatch the P1 panel against M1.
