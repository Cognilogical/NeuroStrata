---
name: adversarial-panel-review
description: 'Run an isolated adversarial review panel over one PR, milestone, or plan, then verify and judge every finding behind a thin gate. One verdict per panel.'
---

# Adversarial panel review

One work item per panel. Independent reviewers, then verification, then a decorated judge. Nothing reaches a report without passing the gate.

The paperthin gate runs **before** the judge and **after** the judge. Reviewers produce claims. The gate, not the reviewers, decides what is true.

## Inputs

- Target: one PR, one milestone packet, or one plan and its execution record.
- Review mode: `precise` for code (a finding must cite file and line), `exhaustive` for plans and docs (risks may be named without citations).
- Context brief: repository, branch, base, commits since base, the files under review, and the governance constraints that apply.
- Personas: three or four reviewers, at least one attacking the requirement itself.

## Panel A: adversarial

Reviewers run in one parallel batch and never see each other's output. Isolation is what makes the panel an ensemble rather than one long review.

| Seat | Lens | Reasoning strategy | Default when |
|---|---|---|---|
| Correctness | Bugs, logic errors, edge cases, lost behavior | Systematic enumeration | Any code |
| Clean-code | Naming, function size, duplication, dead code, test quality | Systematic enumeration | Any code or test change |
| Architecture | Coupling, boundaries, extensibility, fit with adjacent modules | Backward reasoning from the intended outcome | Code or plan |
| Risk | Failure modes, data loss, rollout, dependency and CI risk | Adversarial simulation | Any data-bearing change |
| Requirement Challenger | Challenges the premise: is this the right problem, is the scope right, would a smaller change do? | First principles | Every panel |
| Completeness Checker | Missing sections, unhandled cases, unanswered questions | First principles | Plans and docs |

At most four seats. Include the Requirement Challenger every time. When the work contains code, Correctness and Clean-code are mandatory.

Brief every seat with the same rules:

- Report only findings backed by a file, line, or quoted text, or marked `UNVERIFIED`.
- Severity is `P0` only for a defect in current code, `P1` for a defect or a plan risk that materializes on adoption, `P2` for quality issues.
- One finding per row: `id`, `severity`, `file:line` or `quote`, `claim`, `evidence`, `confidence`.
- No design opinions outside the seat's lens. No fix proposals unless the seat is asked for one.

## Gate 1: paperthin-attribution

Run the `paperthin-review` skill against the panel output with these substitutions:

| Paperthin check | Applies to the panel as |
|---|---|
| Eval before code | Every persona and rule was briefed before any finding was written. |
| RED is real | Every finding cites a location, or is labelled `UNVERIFIED`. |
| GREEN is fresh | Every `P0` and `P1` was re-read at the cited location on the reviewed head. |
| Scope | No persona reviewed outside its lens. No finding outside the target. |
| Safety | No finding asks for a weakened test, a swallowed error, a bypassed gate, or an unauthorized push or receipt. |
| Regression | Each seat's findings cover the regression surface it owns. |
| PR hygiene | Findings are tied to the head SHA they were read at. |
| Order | Paperthin milestone verdicts for the target are present and in order. |

Only `PASS` findings proceed to judging. `HOLD` findings return to the seat that wrote them. `REJECT` findings are dropped with the reason recorded.

## Verification

One verifier per surviving `P0` or `P1`, batched in parallel. Model: SubQ Savant 1.4 Free (`opencode-go/subq-savant-1.4-free`), same as the seats and the judge.

- Read the cited location on the reviewed head.
- Label the finding `VERIFIED`, `INACCURATE`, `MISATTRIBUTED`, `HALLUCINATED`, or `UNVERIFIABLE`.
- Label its epistemic status `CONSENSUS` (independently found by more than one seat), `SINGLE-SOURCE`, or `DISPUTED`.
- A `VERIFIED` `CONSENSUS` outranks a `SINGLE-SOURCE` `P0`. A hallucinated citation drops the finding.

## Debatable points

At most two rounds, only for `DISPUTED` findings. Each round re-briefs the two seats that disagree with the other's claim and the verification label. Stop early once the disagreement left is stylistic. Note sycophancy when more than half of the position changes drift toward the majority without new evidence.

## Panel B: judge

One judge, fresh context, no reviewer history. It receives only the verified and labelled findings.

The judge arbitrates, assigns the final severity, and writes the verdict from a fixed set:

| Verdict | Meaning |
|---|---|
| `APPROVE` | No `VERIFIED` `P0` or `P1`; merge or advance is safe once CI is green. |
| `APPROVE WITH CHANGES` | No `VERIFIED` `P0`; named `P1`s must land before merge. |
| `REQUEST CHANGES` | At least one `VERIFIED` `P0`, or a `P1` that blocks the milestone. |
| `BLOCKED` | The work cannot be judged: missing evidence, unresolved head conflict, or a governance gate that failed. |

## Gate 2: paperthin-attribution on the verdict

Re-run the same eight checks against the judge's output.

- Every `P0` or `P1` the judge introduces must be verified against the source or demoted.
- The verdict must follow from the surviving findings; a verdict stronger than the evidence fails GREEN.
- A verdict that ignores a `VERIFIED` `P0` fails.

Only a `PASS` here is publishable.

## Output

Write two files in the task workspace:

- `panel/<target>-report.md`: verdict, findings by severity, epistemic labels, action items, dissent notes, and the two gate results.
- `panel/<target>-process.md`: which seats ran, which checks were applied in each gate, which findings were dropped and why.

Then hand the report to the `humanizer` skill before it is posted to a PR. It lives at `~/.agents/skills/humanizer/SKILL.md`, outside this repository; when it cannot be reached, say so in the report and post the unedited text rather than skipping the step silently.

## Boundaries

- No implementation. The panel writes findings, not patches.
- No second verdict. One judge, one gate result, one verdict.
- No publishing before Gate 2 passes.
- No publication step that can stall the panel. `humanizer` is optional and external; when it is unreachable the report is posted unedited and says so.
- No unanimous-panel claim of certainty. Shared-model bias means every seat can be wrong in the same direction, and the report says so.
