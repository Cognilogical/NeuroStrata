# NeuroStrata Product Vision

## Core Thesis

NeuroStrata is a single-binary, local-first cognitive memory, enterprise ontology, digital-twin, kinetic-action, and domain-expertise engine for autonomous AI agents. It provides a durable, bitemporal knowledge substrate that agents read, write, and reason over without a cloud dependency. The core belief is that an agent's competence is bounded by what it can reliably remember and formally verify — memory is infrastructure, not an afterthought.

## General-Purpose Project Memory & Ontology

NeuroStrata is a general-purpose, project-oriented memory, knowledge-base, and ontology system. While it ships first-class support for software and document projects, a project does not have to be coding- or document-oriented. Domain facts, entities, operational knowledge, preferences, and rules shared in conversation are stored and linked directly in the project knowledge base — through property-graph memory, W3C RDF/SPARQL 1.1/SHACL, SKOS domain taxonomies, polymorphic digital twins, counterfactual scenarios, and kinetic actions.

The engine unifies:

- A property-graph memory with bitemporal versioning and supersession
- A W3C RDF semantic layer (SPARQL 1.1, SHACL validation, RDF-star provenance)
- SKOS domain taxonomies with linear DAG validation and transitive disjointness reasoning
- Polymorphic digital twins fed by telemetry
- Counterfactual copy-on-write ontology scenarios
- Fail-closed kinetic actions with bitemporal revert logs

Memory and session state belong to a project. The home folder is never a session root unless it is itself a git checkout, so for a session started in the home folder, or in a folder under it that is not a project, neither the daemon nor the harness plugins write session files into the home folder.

## Three-Strata Cognitive Architecture

The memory model is organized into three strata that mirror the cognitive sciences:

1. **Global** — cross-project, always-available knowledge
2. **Domain** — project-scoped and namespace-scoped rules and facts
3. **Task** — the working memory of a single unit of work, including the **Central Executive** task machine that enforces locks and completion gates

A task claim is a lease held by one session, live only while that session keeps calling; its claim decisions are proven in the formal kernel. Moving a task back to open, or to blocked, releases its claim. Row retirement has one predicate across the store, the task gate, and completion extraction: an expiry in any writer shape (integer, float, or RFC 3339), a named replacement, an explicit retirement marker, or an unreadable expiry value all retire the row everywhere, so no surface forgives a row another hides.

Only the session holding a task's claim, or its subagents, may change the task's status or complete it. A sessionless caller cannot bypass a live claim held by another session on the daemon's MCP and HTTP handlers; that guarantee covers the principal each route resolves, and the session ids routes accept are used as given rather than authenticated (an empty, `unknown` or bearer-string id is not proof of identity), so claim exclusivity is what keeps a live session's task. Another session takes a live claim only by an explicit takeover with a reason and authenticated admin/owner authority (caller-supplied takeover args alone are not sufficient), which the claim's history records. Holder-gate refusals do not disclose the raw holder session id. The holder rule (`may_change_status`) and the claim decision (`evaluate_claim_decision`) are the decisions proven in the formal kernel, with `TaskClaim.lean` and `tests/lean_parity_test.rs` covering those rules only. The trust boundaries around them belong to the daemon and the claim adapter, not to the kernel: `names_holder` must come from the stored claim, the caller's session is resolved into a holder relation by the adapter rather than passed to the kernel, and the status→state mapping stays in `task::claim::refuse_non_holder` outside the verified surface: a row with a claim object uses that claim's liveness for every status, while an unclaimed row keeps main's rule (`in_progress` reads the task's last update, every other status reads `Stale`), and the Lean parity surface verifies the holder rule, not that mapping.

On top of these strata sits **SynapticGraph**, the retrieval substrate: a usage-and-provenance gain subtracted from vector distance, then a bounded directed graph expansion over `RELATES_TO`/`CONTAINS`/`GOVERNS` edges. Retrieval is deterministic and never depends on lexical search.

## Evaluation Axes & Non-Goals

**What NeuroStrata optimizes for:**

- Local-first, single-binary deployment with no mandatory cloud service
- Bitemporal correctness — every memory mutation is versioned and revertible
- Formal verification of the core decision kernels and state machines — Lean 4 parity for the taxonomy, procedure, and connector theorems, plus Kani bounded proofs for gate, budget, bounds, and ordering properties
- v1.19.1 generational context graph: LadybugDB and the Episodic Buffer form the persistent heap; `working_set` is a bounded 4,096-byte L1 cache with a 3-tier KV-cache projection (Tier 0 cache-stable Golden Rules prefix, Tier 1 quantized 8-message stride folding with a 12-message hot tail, and Tier 2 tail delta with typed `working_set.edges`, 1-hop/2-hop spreading activation, pre-turn prompt activation, and deterministic zero-LLM compaction takeover). The Rust/Lean/TypeScript GC decision kernel applies TTL and budget eviction, quantized stride folding, and cache-tier routing, replaces eligible nodes with deterministic pointer stubs of at most 192 bytes, and promotes re-referenced stubs on fitting page faults. A 3,969-row Rust/Lean parity corpus, 32 Kani symbolic proof harnesses, and an 8-mutant Kani mutation gate pin the eviction, reset, and stride-folding behavior.
- v1.19.0 certified OWL 2 RL materialization: a 36-rule formal kernel (`Owl2RlRuleId::ALL` enumerates 36 rule IDs, all emitted by the certified audit path as derivation/violation steps, including the `owl-universe` axiom family) independently verifies a complete derivation certificate for every inferred triple, with Lean parity evidence. Certification covers only this implemented kernel — not arbitrary reasoning. Property semantics are certified in both directions: `ScmEqp1`/`ScmEqp2` prove `owl:equivalentProperty` entails each sub-property direction, and `prp-spo2` certifies bounded N-hop property-chain derivations (`MAX_PRP_SPO2_CHAIN_DEPTH = 256`). Certificate steps carry a widened `u16` premise count (cap 65,535 premises) so large `owl:oneOf`/list witnesses remain certifiable. The 36-rule table has a single canonical source (`src/schemas/owl2rl-rules.v1.json`): `scripts/gen-owl2rl-rules.mjs` generates the adapter enum, the standalone kernel enum, and the Lean mirror (`proofs/NeuroStrata/DerivationCertificate.lean`), and parity tests fail on any one-entry drift among the three.
- v1.19.0 fail-closed gates: pre-push and staged-quality checks no longer silently succeed when a checker is missing or exits abnormally.
- The shell-exemption kernel bounds caller JSON nesting at 64 levels and fails closed on payloads it cannot fully validate, so hostile input cannot overflow the daemon stack. It exempts only read-style commands from the mutating guard path (read-style `git`/`gh`, the `cargo` check/test family, and plainly read-only commands such as `ls`, `cat`, `grep` and `find` without `-exec`/`-delete`). Any redirect, even `2>/dev/null`, keeps the call mutating. So does a mutating segment anywhere in the chain. The plainly read-only commands are exempt only with a bare command name, no env-assignment prefix and plain ASCII words (letters, digits, `. _ - / = : , @ +`); quoting, globs and expansions keep them mutating. Any command holding whitespace other than space, tab or line feed (CR, U+00A0, U+0085, U+2028, U+FEFF and the rest of Unicode whitespace) stays mutating, because PowerShell splits words on some of those characters. Its scans stay linear in the payload length, so a long run of blanks cannot stall the guard. The read-only command classifier stays in its own kernel module with unit and Lean-parity coverage. A JSON payload is found after skipping JSON whitespace (space, tab, LF, CR), so a CRLF before `{` still unwraps; any other leading character, such as U+FEFF or U+0085, leaves the payload a raw command, which stays mutating.
- Graph-first exploration that keeps agent context windows small
- Deterministic, auditable retrieval

**Non-goals:**

- NeuroStrata is not a vector database product; embeddings are a means, not the mission
- It is not a chat application or RAG product — clients like **Digital Twins** surfaces and UI panels are thin shims over the core
- It never trades bitemporal correctness or gate safety for recall speed
- It does not couple core logic to a single agent harness; a **WorkflowConnector** and harness plugin layer keep the core tool-agnostic

The engine exists so that an agent can **remember**, **reason**, and **act** — with **Digital Twins** grounding state, **Kinetic Actions** mutating it safely, and a **SKOS Taxonomy** giving the agent subject-matter expertise — all inside one auditable local binary.

## Verification Note — Rust Edition 2024

The workspace moved from Rust edition 2021 to edition 2024. `src/formal_kernel.rs`
is reformatted with the rest of the tree but keeps its functions, guards and
outputs unchanged: the file stays inside the common subset of both editions
because `proofs/scripts/extract-aeneas.sh` compiles it standalone with
`rustc --edition=2021` for the Aeneas extraction, where `if let` chains are
unavailable, so its nested conditions stay nested. The core thesis above is
unaffected — no tool, gate or reasoning contract changed.
