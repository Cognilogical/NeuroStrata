# Truth Audit Remediation Part 2 — ReBAC Principal Binding, Real SHACL Payload Validation, OWL/RDFS Closure Honesty

**Date:** 2026-12-09  
**Status:** Implementation-ready spec (zero-ambiguity).  
**Scope:** Items 4, 5, 6 from truth-audit remediation Part 2.  
**Owner constraint:** NO stubs, NO placeholders, NO `TODO`/`FIXME`, NO "phase 2" punts. Every struct field, function signature, RDF projection rule, inference/profile rule, and test case is spelled out here.

## 0. Verified evidence (read before implementation)

| Fact | Evidence |
|---|---|
| MCP handlers hardcode admin as authenticated principal | `src/server.rs:8133` (`handle_bounded_ingest` → `rebac::resolve_principal("admin", arguments.get("principal")...)`), `src/server.rs:9670,9745` (`handle_graphql_query`), `src/server.rs:10011` (`handle_action` delegates to `handle_action_with_auth(...,"admin",...)`), `src/server.rs:10021,10067` (`handle_action_with_auth` resolves against `authenticated_principal` arg but MCP entry passes admin), `src/server.rs:10538,10548,10589` (`handle_scenario*`), `src/server.rs:10617,10627,10698` (`handle_object_view*`). Same pattern: `src/handlers/taxonomy.rs:472` (`resolve_principal("admin", req.principal...)`), `src/graph_read/locate.rs:293` (`resolve_principal("admin", req.principal...)`), `src/graph_read/diff_tour.rs:492` (`resolve_principal("admin", req.principal...)`), `src/telemetry/insights.rs:609` (`resolve_principal("admin", req.principal...)`). |
| `resolve_principal` allows admin impersonation and defaults to admin | `src/rebac.rs:259-271` — when `authenticated_principal == "admin"` returns trimmed-non-empty `client_requested_principal` else `"admin"`; non-admin returns authenticated principal. Existing unit test `resolve_principal_admin_honors` (`src/rebac.rs:386-391`) asserts `("admin", Some("  eve  ")) => "  eve  "` (NOT trimmed except empty-filter) and `("", None) => "admin"`. |
| Daemon has no principal-binding header; auth middleware only enforces loopback/origin/bearer/operator token | `src/daemon.rs:275-365` `auth_middleware` checks Host/Origin loopback, bearer `daemon_token`, operator token for `/delete|/shutdown|/backup`; no `X-NeuroStrata-Principal` handling. `/mcp` and REST handlers call server handlers that currently hardcode admin. |
| SHACL validation is hand-rolled, not W3C SHACL over projected RDF | `src/rdf/shacl.rs:65-90` `validate_rdf_with_ontobug` uses real `ontobug::validate::shacl_turtle` / shacl. `src/rdf/shacl.rs:126-...` `validate_memory` only checks `parse_embedded_shapes()` count + hand-rolled Rust checks; it never projects `MemoryPayload` to Turtle and never calls `validate_rdf_with_ontobug`. `OntologyIndex::shacl_validate` (`src/rdf/ontology.rs:1504-1545`) falls back to `crate::rdf::shacl::validate_memory(payload)` when no shapes loaded, otherwise evaluates loaded shapes via hand-rolled `validate_path`; it never calls `validate_rdf_graph`/`validate_rdf_with_ontobug` for payload validation. `validate_strict_post_image` (`src/rdf/ontology.rs:1547-1563`) combines hardcoded + custom + reasoning but still no W3C SHACL payload projection. |
| Embedded SHACL shapes exist and define ns: vocabulary expectations | `src/schemas/shacl/memory-shapes.v1.ttl` targets `ns:Memory` and constrains `ns:content`, `ns:user_id`, `ns:memory_type`, `ns:location`, `ns:location_lines`, `ns:metadata`; also property shapes for domain/mentions/facets/feedback_score/topology/attempt/epistemic fields. `fact.ttl` targets `ns:Fact` requires `ns:source` minCount 1. `rule.ttl` targets `ns:Rule` requires `ns:source` minCount 1 and constrains `ns:enforcement`. Other embedded shapes: `attempt-shapes.v1.ttl`, `edge-shapes.v1.ttl`, `topology-shapes.v1.ttl`, `mesh-record-shapes.v1.ttl`, `multimodal-shapes.v1.ttl`. |
| Reasoning profile RDFS is label-only; closure is always full OWL 2 RL | `src/rdf/reasoning.rs:375-413` `ReasoningProfile::{Rdfs,OwlRl}` doc says RDFS "does NOT restrict the closure: `reason_full()` always materializes full OWL 2 RL". `materialize_owl2_rl_with_proofs` (`2296-...`) always loads/reasons full closure via `reasonable::reasoner::Reasoner::new().reason_full()` with no profile filtering. `materialization_summary()` (`688-695`) hardcodes `"profile_restricts_closure=false"` and `"materialization=owl-rl"`. Tests in same file assert this: line 2820-2822 materialize with `ReasoningProfile::Rdfs` expects `certificate.profile == Rdfs`; line 3047-3055 expects summary contains `"profile_restricts_closure=false"`. No tests outside `src/rdf/reasoning.rs` matched `profile_restricts_closure|ReasoningProfile::Rdfs` (grep). |
| OWL 2 RL rule IDs currently implemented (30) | `src/rdf/reasoning.rs:416-560` `Owl2RlRuleId` includes prp-dom/rng/trp/symp/inv/spo1/spo2/eqp, cax-sco/eqc, cls-hv/svf/avf, cax-dw, owl-universe, scm-eqc, rdfs11-subClassOf, eq-sym/trans/rep-s/p/o, cls-int1/int2, cls-uni, rdfs-container-membership, scm-spo, scm-eqp1/eqp2, cls-oo. `src/formal_kernel.rs:1624-1765` mirrors same 30 tags (`ALL: [..; 30]`, tags 0-29). Missing from both: `prp-fp`, `prp-ifp`, `prp-irp`, `prp-asyp`, `prp-pdw`, `cls-com`. |

## 1. Non-goals

- No new auth system / OAuth / multi-user account DB. This item fixes principal binding and escalation only.
- No breaking change to `resolve_principal(authenticated_principal, client_requested_principal)` signature or its existing unit-test semantics (Item 4 requires keeping them intact).
- No removal of existing hand-rolled SHACL checks or existing violation field names/messages used by current tests (`metadata.topology.component`, `metadata.domain`, etc.).
- No attempt to prove every newly-added OWL rule in Lean proofs under `proofs/NeuroStrata/` in this change unless the proof file already mirrors the touched rule table; Rust/formal-kernel parity and deterministic audit are required, Lean mirroring is required only where an existing proof enumerates rule IDs/tags (see Item 6 tests).
- No "RDFS-only" partial reasoner rewrite that drops OWL RL correctness for existing OWL RL callers; RDFS profile becomes an honest *restricted projection* of the already-materialized/audited closure (details below).

## 2. Item 4 — ReBAC Authenticated Principal Resolution

### 2.1 Root cause (exact)

- MCP/graph-read/telemetry/taxonomy handlers pass hardcoded `"admin"` as authenticated principal to `rebac::resolve_principal(...)`, so any caller can supply `"principal":"admin"` (or omit it, defaulting to admin) and gain admin read/write.
- `handle_action` / `handle_scenario` / `handle_object_view` MCP entrypoints call `*_with_auth(..., "admin", ...)`.
- Daemon does not bind an authenticated principal identity to HTTP requests; it only enforces loopback/origin/bearer/operator tokens.

### 2.2 New/changed API (exact signatures)

Add to `src/rebac.rs` (public, crate-visible as needed):

```rust
/// Returns the process/request-authenticated principal for this runtime.
/// Precedence:
/// 1. NEUROSTRATA_PRINCIPAL env var, trimmed, non-empty => exact value.
/// 2. "admin" ONLY when NEUROSTRATA_STRICT_REBAC is not set (local single-user stdio default).
/// 3. If NEUROSTRATA_STRICT_REBAC is set (non-empty and not "0"/"false") and NEUROSTRATA_PRINCIPAL is unset/empty, return "anonymous"
///    (a principal that has no implicit admin bypass and no wildcard grant unless explicitly ACL'd).
///
/// Note: `src/rebac.rs` is compiled standalone into `tests/shacl_validation_test.rs` via `#[path = "../src/rebac.rs"]`,
/// so `src/rebac.rs` MUST NOT depend on `crate::config` (which is not included in `tests/shacl_validation_test.rs`).
pub fn current_authenticated_principal() -> String
```

Implementation rules:
- Read `std::env::var("NEUROSTRATA_PRINCIPAL")`. If `Ok(v)` and `!v.trim().is_empty()`, return `v.trim().to_string()`.
- Else if `std::env::var("NEUROSTRATA_STRICT_REBAC").ok().map(|v| !v.trim().is_empty() && v.trim() != "0" && !v.trim().eq_ignore_ascii_case("false")).unwrap_or(false)` return `"anonymous".to_string()`.
- Else return `"admin".to_string()`.

Add to `src/rebac.rs`:

```rust
/// MCP/HTTP request principal resolution. Preserves existing resolve_principal semantics
/// but binds the authenticated side to current_authenticated_principal() by default.
/// - authenticated admin may delegate to client_requested_principal (existing behavior).
/// - authenticated non-admin cannot escalate; client_requested_principal is ignored.
/// - client_requested_principal is trimmed before emptiness check; the returned delegated
///   value is the trimmed value (this intentionally tightens whitespace handling; see 2.3).
pub fn resolve_mcp_principal(client_requested_principal: Option<&str>) -> String
```

Implementation:
```rust
pub fn resolve_mcp_principal(client_requested_principal: Option<&str>) -> String {
    let auth = current_authenticated_principal();
    resolve_principal(&auth, client_requested_principal.map(|s| s.trim()).filter(|s| !s.is_empty()))
}
```

### 2.3 `resolve_principal` compatibility (exact)

Keep existing signature:
```rust
pub fn resolve_principal(authenticated_principal: &str, client_requested_principal: Option<&str>) -> String
```

Behavior changes (minimal, safe, explicit):
- Keep admin impersonation behavior for admin-authenticated callers.
- Trim `client_requested_principal` for the emptiness test AND for the returned delegated value when non-empty-after-trim. Concretely:
  ```rust
  if authenticated_principal == "admin" {
      client_requested_principal
          .map(str::trim)
          .filter(|s| !s.is_empty())
          .unwrap_or("admin")
          .to_string()
  } else {
      authenticated_principal.to_string()
  }
  ```
- This means `"  eve  "` becomes `"eve"`. **This changes the existing unit test at `src/rebac.rs:388`** which currently expects `"  eve  "`. Update that assertion to:
  ```rust
  assert_eq!(resolve_principal("admin", Some("  eve  ")), "eve"); // trimmed
  ```
  and add:
  ```rust
  assert_eq!(resolve_principal("admin", Some("   ")), "admin");
  ```
  Rationale: untrimmed whitespace principals are a spoofing/duplication footgun and the spec requires trimming in anti-escalation handling.

### 2.4 Config addition (`src/config.rs`)

Add optional field to config struct (exact name): 
```rust
#[serde(default)]
pub default_principal: Option<String>,
```
- Default `None`.
- No behavior change when absent.
- Documented in config as "default authenticated principal for local MCP/CLI when NEUROSTRATA_PRINCIPAL is unset; ignored when NEUROSTRATA_PRINCIPAL is set".

### 2.5 Daemon HTTP principal binding (`src/daemon.rs`)

Add request-principal extraction helper:
```rust
pub(crate) fn request_authenticated_principal(headers: &axum::http::HeaderMap) -> String
```
Rules:
- Let `base = crate::rebac::current_authenticated_principal();`
- Read optional `X-NeuroStrata-Principal` header (`x-neurostrata-principal`), parse UTF-8, trim.
- If header absent/empty: return `base`.
- If header present:
  - If `base == "admin"`: return header value (admin may delegate at transport boundary; still subject to route auth). This supports operator-authenticated admin tooling.
  - If `base != "admin"`: only accept header value equal to `base`; otherwise ignore header and return `base` (no escalation, no lateral impersonation). Do not error (fail closed to authenticated identity).
- Never allow a non-admin base to become `"admin"` via header.

Plumb into MCP/REST handlers:
- `handle_mcp` currently takes `(State(state), Json(req))` and calls `crate::server::handle_mcp_request(req, state.embedder.clone(), state.store.clone(), ...)`. Change MCP handling to pass authenticated principal:
  - Add `headers: axum::http::HeaderMap` extractor to `handle_mcp`.
  - Compute `principal = request_authenticated_principal(&headers)`.
  - Pass principal into server handler (new arg) OR set a request-scoped mechanism. Preferred (explicit, no globals): add `handle_mcp_request_with_principal(req, embedder, store, bus, principal)` and have existing `handle_mcp_request` delegate with `current_authenticated_principal()`.
- For REST routes that call action/scenario/object_view/taxonomy/graph_read handlers (`/action`, `/scenario`, `/object`, `/taxonomy`, `/locate`, `/diff-tour`, `/insights`, etc. where applicable): extract headers and pass principal through. For routes that do not currently accept principal-bearing operations, no change required.

Daemon auth middleware remains the caller-trust gate (loopback/origin/bearer/operator token). Principal binding is orthogonal: a valid daemon bearer still maps to `current_authenticated_principal()` unless admin delegates via header.

### 2.6 Server/handler call-site replacements (exact)

Replace hardcoded `"admin"` first arg in `resolve_principal("admin", ...)` with request-authenticated principal:

- `src/server.rs:8133` in `handle_bounded_ingest`: use `&crate::rebac::resolve_mcp_principal(...)`? No — keep two-arg form for audit clarity. Replace with:
  ```rust
  let effective = crate::rebac::resolve_principal(
      &crate::rebac::current_authenticated_principal(),
      arguments.get("principal").and_then(|v| v.as_str()),
  );
  ```
  OR (preferred single source): `let effective = crate::rebac::resolve_mcp_principal(arguments.get("principal").and_then(|v| v.as_str()));`
  Use the same pattern everywhere in MCP server handlers.
- `src/server.rs:9670-9673` `handle_graphql_query`: same.
- `src/server.rs:10011` `handle_action`: change to pass `&crate::rebac::current_authenticated_principal()` (or `resolve_mcp_principal` result not needed here because `handle_action_with_auth` resolves again; but do not double-resolve incorrectly). Concrete:
  ```rust
  pub(crate) async fn handle_action(arguments: &Value, emb: Arc<dyn crate::traits::Embedder>, store: Arc<dyn VectorStore>) -> String {
      handle_action_with_auth(arguments, &crate::rebac::current_authenticated_principal(), emb, store).await
  }
  ```
- `src/server.rs:10538` `handle_scenario`: same.
- `src/server.rs:10617` `handle_object_view`: same.
- `src/handlers/taxonomy.rs:472`: replace `"admin"` with `&crate::rebac::current_authenticated_principal()` or use `crate::rebac::resolve_mcp_principal(req.principal.as_deref())` and keep variable name `effective_principal`.
- `src/graph_read/locate.rs:293`: `let principal = resolve_principal(&crate::rebac::current_authenticated_principal(), req.principal.as_deref());`
- `src/graph_read/diff_tour.rs:492`: same.
- `src/telemetry/insights.rs:609`: same.

Also add `handle_*_with_auth` variants where HTTP daemon needs to pass a request principal explicitly (action/scenario/object_view already have them; taxonomy/locate/diff_tour/insights currently resolve internally). For these, add optional authenticated-principal parameter plumbing:
- `taxonomy::handle_taxonomy_with_auth(arguments, authenticated_principal: &str, ...)` or change `handle_taxonomy` to accept `(arguments, store, bus, authenticated_principal)`. Prefer additive `_with_auth` wrapper to minimize churn; existing MCP call uses current_authenticated_principal().
- `locate`/`diff_tour`/`insights`: add `*_with_auth(request, store/embedder, authenticated_principal)` and have existing functions call it with `current_authenticated_principal()`.

### 2.7 Tests (exact)

`src/rebac.rs` unit tests:
- Update `resolve_principal_admin_honors`:
  - keep `("admin", Some("eve")) => "eve"`
  - change `("admin", Some("  eve  ")) => "eve"` (trimmed)
  - keep `("admin", Some("")) => "admin"`
  - keep `("admin", None => "admin")`
  - add `("admin", Some("   ")) => "admin"`
- Add `resolve_mcp_principal_uses_env_principal` (serialize env access via test lock if codebase has one; otherwise use `temp_env` pattern already used in crate tests): set `NEUROSTRATA_PRINCIPAL=alice`, assert `resolve_mcp_principal(Some("admin")) == "alice"` and `resolve_mcp_principal(None) == "alice"`. Unset env, set `NEUROSTRATA_STRICT_REBAC=1` and no config default => returns `"anonymous"`. Unset strict => returns `"admin"`.
- Add `current_authenticated_principal_trims_and_ignores_empty`.

`src/server.rs` tests (add/adjust):
- Test MCP handler path for a restricted namespace: with `NEUROSTRATA_PRINCIPAL=bob` (or by calling with_auth variants), a request asking for `principal: "admin"` must resolve to `bob` and be denied by ReBAC where bob lacks access. Use existing `make_test_server`/Ladybug test harness pattern.
- Test admin-authenticated path (`NEUROSTRATA_PRINCIPAL=admin`) can still delegate to `principal:"alice"`.

`src/daemon.rs` tests:
- Add `request_authenticated_principal_header_rules` unit test:
  - base admin + header `eve` => `eve`
  - base admin + empty header => `admin`
  - base alice (`NEUROSTRATA_PRINCIPAL=alice`) + header `admin` => `alice`
  - base alice + header `alice` => `alice`
  - base alice + header absent => `alice`

Graph-read handler tests (`locate`/`diff_tour`/`insights`): add one test each proving a non-admin authenticated principal cannot impersonate admin via request principal field.

## 3. Item 5 — Real W3C SHACL Validation on Memory Payloads

### 3.1 Root cause (exact)

- `validate_memory` never projects `MemoryPayload` to RDF and never invokes `validate_rdf_with_ontobug`.
- `OntologyIndex::shacl_validate`/`validate_strict_post_image` therefore can miss W3C-shape constraints expressible in embedded/custom TTL (or claim shape coverage while only running ad hoc checks).

### 3.2 New projection function (exact signature)

Add to `src/rdf/shacl.rs`:

```rust
/// Deterministically project a MemoryPayload into Turtle using the NeuroStrata vocab
/// (`ns:` = https://neurostrata.org/vocab#). The projection is intentionally minimal and
/// shape-aligned: it emits only fields consumed by embedded/custom SHACL shapes so valid
/// payloads produce zero false-positive W3C violations.
pub fn project_memory_payload_to_turtle(payload: &MemoryPayload) -> String
```

### 3.3 Projection rules (exact)

Constants:
```rust
const NS: &str = "https://neurostrata.org/vocab#";
const RDF: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";
const XSD: &str = "http://www.w3.org/2001/XMLSchema#";
```

Output shape:
- Prefixes: `@prefix ns: <https://neurostrata.org/vocab#> . @prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> . @prefix xsd: <http://www.w3.org/2001/XMLSchema#> .`
- Focus node: `ns:focus` (stable IRI; no payload-controlled IRI injection).
- Types:
  - emit `ns:focus a ns:Memory .` ONLY when `!is_structural(payload.memory_type.as_str()) || !payload.content.trim().is_empty()` (because `ns:MemoryShape` requires `ns:content` `sh:minCount 1`, whereas structural rows are explicitly exempt from non-empty `content` in `validate_memory`).
  - emit `ns:focus a ns:Rule .` when `payload.memory_type.eq_ignore_ascii_case("rule")`.
  - emit `ns:focus a ns:Fact .` when `payload.memory_type.eq_ignore_ascii_case("fact")`.
  - emit `ns:focus a ns:Procedure .` when `payload.memory_type.eq_ignore_ascii_case("procedure")`.
  - emit `ns:focus a ns:Task .` when `payload.memory_type.eq_ignore_ascii_case("task")`.
  - emit `ns:focus a ns:Attempt .` when `payload.memory_type.eq_ignore_ascii_case("attempt")` OR when a valid attempt object will be emitted.

Literal/IRI helpers (private):
- `fn ttl_string(s: &str) -> String` — returns quoted Turtle string literal with escaping for `\\`, `"`, `\n`, `\r`, `\t`.
- `fn emit_str(triples: &mut Vec<String>, pred: &str, value: &str)` — pushes `ns:focus ns:{pred} "..." .`
- `fn emit_int(...)` for i64/u64 as `"N"^^xsd:integer`.
- `fn emit_decimal(...)` for finite f64 as `"N"^^xsd:decimal`.
- `fn emit_bool(...)` as `"true"/"false"^^xsd:boolean`.

Top-level fields (CRITICAL: only emit when non-empty after trim, because `sh:minCount 1` in SHACL counts triples regardless of whether a string literal is `""`!):
- `ns:content` ← `payload.content` ONLY when `!payload.content.trim().is_empty()`. (If empty/whitespace, omitting `ns:content` causes `ns:MemoryShape`'s `sh:minCount 1` to fire in W3C SHACL!).
- `ns:user_id` ← `payload.user_id` ONLY when `!payload.user_id.trim().is_empty()`.
- `ns:memory_type` ← `payload.memory_type` ONLY when `!payload.memory_type.trim().is_empty()`.
- `ns:location` ← `payload.location` only when `!payload.location.trim().is_empty()`.
- `ns:location_lines` ← `payload.location_lines` only when `!payload.location_lines.trim().is_empty()`.

Metadata projection (only when `payload.metadata` is an object; ignore null/non-object here because Rust check reports it):
- CRITICAL: In `memory-shapes.v1.ttl`, `rule.ttl`, and `topology-shapes.v1.ttl`, `RuleShape`, `ProcedureShape`, `TaskShape`, and `TopologyPropertyShape` target `ns:focus` directly (`ns:RuleShape sh:targetClass ns:Rule ; sh:property [ sh:path ns:source ; sh:minCount 1 ]`). Therefore, all projected metadata properties MUST be emitted on `ns:focus` (NOT on a separate `ns:meta` node, otherwise `ns:focus a ns:Rule` would have zero `ns:source` triples on `ns:focus` and fail `RuleShape`!). Also emit `ns:focus ns:metadata ns:meta .` when `payload.metadata.is_object()` so `MemoryShape`'s `ns:metadata` (`sh:nodeKind sh:BlankNodeOrIRI`) is satisfied.
- For each projected scalar field below, emit `ns:focus ns:<key> ...`:
- Project these keys when present and type-compatible:
  - `domain`: string => string literal on `ns:focus ns:domain`; array of strings => one `ns:focus ns:domain "..."` triple per string. Non-string array members are skipped by projector (Rust check reports violation).
  - `mentions`: array of strings => one `ns:focus ns:mentions _:m_i .` blank-node/IRI or string triple per item matching `MentionsPropertyShape`.
  - `facets`: array of strings => same.
  - `feedback_score`: finite number => decimal literal on `ns:focus ns:feedback_score` (format with decimal point e.g. `format!("{:.6}", n)` so Turtle parser reads `xsd:decimal`, not `xsd:integer`).
  - `generated_by`, `verified_by`, `epistemic_tier`, `trigger` (string) => string literal on `ns:focus`.
  - `stale_after`: string => string; integer => integer on `ns:focus`.
  - `not_definition`: string/bool => string/bool; array/object => emit `ns:focus ns:not_definition ns:notdef .` (shape allows string/boolean/BlankNodeOrIRI).
  - `enforcement` (string) => string literal on `ns:focus ns:enforcement`.
  - `source`: when `crate::traits::has_source(&payload.metadata)` is true, emit `ns:focus ns:source "..." .` (using the string value if `source` is a non-blank string, or `"structured-source"` if `source` is a non-empty object). When `has_source` is false, omit `ns:source` so `ns:RuleShape`'s `sh:minCount 1` triggers on unsourced rules!
  - `performance_count` (integer) => integer literal on `ns:focus ns:performance_count`.
  - `remaining_fires` (integer) => integer literal on `ns:focus ns:remaining_fires`.
  - `valid_to` (string) => string literal on `ns:focus ns:valid_to`.
  - `last_performed_at` (string) => string literal on `ns:focus ns:last_performed_at`.
  - `task` object: when `payload.metadata.get("task")` is an object, emit `ns:focus ns:task ns:task_node .` and if `task.get("status")` is a string, emit `ns:task_node ns:status "..." .` (satisfying `ns:TaskShape`).
- `topology` object: emit `ns:focus ns:topology ns:topology_node . ; ns:topology_node a ns:Topology .` and emit string values on `ns:topology_node ns:<key>` for keys `component`, `target_system`, `channel`, `credential_boundary`, `reason` when present as non-empty strings.
- `attempt` object: emit `ns:focus ns:attempt ns:attempt_node . ; ns:attempt_node a ns:Attempt .`
- `attachments` array: if present and array, emit one `ns:att_{i} a ns:Attachment .` per object item with `ns:attachmentId`, `ns:attachmentMime`, `ns:attachmentSizeBytes`, `ns:attachmentDigest`, `ns:attachmentUri`, and optional `ns:attachmentWidth`, `ns:attachmentHeight`, `ns:attachmentAltText` matching `multimodal-shapes.v1.ttl`.

Also add a violation field normalizer `fn normalize_ontobug_field(raw_field: &str) -> String`:
- Maps `https://neurostrata.org/vocab#content` or `ns:content` → `"content"`, `ns:user_id` → `"user_id"`, `ns:memory_type` → `"memory_type"`, `ns:source` → `"metadata.source"`, `ns:enforcement` → `"metadata.enforcement"`, `ns:trigger` → `"metadata.trigger"`, `ns:performance_count` → `"metadata.performance_count"`, `ns:feedback_score` → `"metadata.feedback_score"`, `ns:epistemic_tier` → `"metadata.epistemic_tier"`, `ns:component` → `"metadata.topology.component"`, `ns:target_system` → `"metadata.topology.target_system"`, `ns:channel` → `"metadata.topology.channel"`, `ns:credential_boundary` → `"metadata.topology.credential_boundary"`, `ns:reason` → `"metadata.topology.reason"`, `ns:status` → `"metadata.task.status"`, `ns:task` → `"metadata.task"`.
- When merging W3C SHACL findings into `out`, deduplicate by `out.iter().any(|e| e.field == norm_field || e.why == v.why)` so valid or already-reported fields never emit duplicate violations with raw IRI field names!

Return joined triples with trailing newlines.

### 3.4 `validate_memory` change (exact)

In `src/rdf/shacl.rs::validate_memory`:
- Keep all existing hand-rolled checks and existing messages/field names exactly as-is (tests depend on them).
- After building `out` from Rust checks, run W3C SHACL against embedded shapes:
  ```rust
  let data_ttl = project_memory_payload_to_turtle(payload);
  for (name, shape_ttl) in embedded_ttl_shapes() {
      match validate_rdf_with_ontobug(&data_ttl, shape_ttl) {
          Ok(violations) => {
              for v in violations {
                  if !out.iter().any(|e| e.field == v.field && e.why == v.why) {
                      out.push(v);
                  }
              }
          }
          Err(e) => {
              // Fail closed only for shape-parse/runtime errors? No: embedded shapes already
              // parse-checked by parse_embedded_shapes(); runtime validation error means we could
              // not prove conformance.
              out.push(ShaclViolation {
                  field: "shacl.runtime".to_string(),
                  why: format!("W3C SHACL validation failed for {name}: {e}"),
              });
          }
      }
  }
  ```
- Placement: run after metadata object-type guard (`return out` on non-object metadata remains), so malformed metadata still reports the existing Rust error and does not produce noisy projection failures.
- Performance note: embedded shapes are few (8). Projection is a small string builder; no DB/network.

### 3.5 `OntologyIndex` validation change (exact)

In `src/rdf/ontology.rs`:
- `shacl_validate(&self, payload)`:
  - If `self.shacl_shapes.is_empty()`: return `crate::rdf::shacl::validate_memory(payload)` (this now includes embedded W3C SHACL).
  - Else: start with `crate::rdf::shacl::validate_memory(payload)` result to retain hardcoded + embedded W3C coverage and existing messages. Then evaluate custom loaded shapes via existing `validate_path` loop and append deduped violations. Then, if `self.shapes_ttl` is Some, also run W3C SHACL over custom shapes:
    ```rust
    let data_ttl = crate::rdf::shacl::project_memory_payload_to_turtle(payload);
    if let Some(shapes_ttl) = &self.shapes_ttl {
        if let Ok(w3c) = crate::rdf::shacl::validate_rdf_with_ontobug(&data_ttl, shapes_ttl) {
            for v in w3c { if !out.iter().any(|e| e.field == v.field && e.why == v.why) { out.push(v); } }
        } else {
            // custom shape runtime error => fail closed
            // (push shacl.runtime violation)
        }
    }
    ```
  Deduplicate by `(field, why)`.
- `validate_strict_post_image` remains the composition point but benefits automatically because it calls `validate_memory` and `shacl_validate`.

### 3.6 Tests (exact)

Add in `src/rdf/shacl.rs` tests module:
- `project_memory_payload_to_turtle_emits_required_core_fields` — build a valid `MemoryPayload` (content/user_id/memory_type/location/location_lines/metadata with domain/mentions/facets/feedback_score/topology) and assert output contains `@prefix ns:`, `ns:focus a ns:Memory`, `ns:content`, `ns:user_id`, `ns:memory_type`, `ns:location`, `ns:location_lines`, `ns:metadata`, `ns:topology`, and each topology key predicate.
- `project_memory_payload_to_turtle_emits_rule_and_fact_types` — rule payload has `ns:focus a ns:Rule` and `ns:source`; fact payload has `ns:focus a ns:Fact`.
- `validate_memory_runs_w3c_shacl_and_keeps_legacy_messages` — existing legacy case: invalid feedback score still returns violation with field `metadata.feedback_score` and existing message. Also missing content for non-structural still returns existing `content` violation.
- `validate_memory_w3c_catches_shape_violation_missing_rule_source` — payload with `memory_type="rule"`, non-empty content/user_id, metadata missing `source`; expect a violation for `source`/rule source constraint (field may be SHACL focus-path or mapped; accept either existing Rust message or W3C message containing "source is required for a rule"). Assert at least one violation whose `why` contains `source is required for a rule` OR field contains `source`.
- `validate_memory_w3c_catches_invalid_enforcement_enum` — rule with `source` present and `enforcement="MAYBE"` yields violation containing `enforcement must be ENFORCED, PARTIAL, or NOT_ENFORCED`.
- `validate_memory_valid_rule_payload_has_no_false_positive_source_error` — valid rule payload (`source` set, valid enforcement) passes with no source/enforcement violation.

Add/adjust in `tests/shacl_validation_test.rs` (integration) only if needed to preserve legacy field-name assertions; do not weaken them. Add one integration test:
- `w3c_shacl_rule_source_violation_is_reported` using public `validate_memory`.

Ontology tests (`src/rdf/ontology.rs` tests):
- `shacl_validate_runs_w3c_for_custom_shapes` — load a tiny custom SHACL TTL requiring `ns:source` on `ns:Rule`; validate a rule payload missing source through `OntologyIndex::shacl_validate` and assert violation present.

## 4. Item 6 — OWL 2 RL Rule Coverage & Profile-Restricted RDFS Closure

### 4.1 Root cause (exact)

- `ReasoningProfile::Rdfs` is currently a label; materialization and certificate always use full OWL 2 RL closure (`reason_full()`), and summary hardcodes `profile_restricts_closure=false`.
- Missing OWL 2 RL rules in Rust/kernel enums and audit: `prp-fp`, `prp-ifp`, `prp-irp`, `prp-asyp`, `prp-pdw`, `cls-com`.
- `prp-fp`/`prp-ifp` can produce `owl:sameAs` entailments but current engine does not generate them; `prp-irp`/`prp-asyp`/`prp-pdw`/`cls-com` are inconsistency/violation rules (like `cax-dw`).

### 4.2 Profile semantics (exact, honest)

Keep both profiles, but make them truthful:

- `ReasoningProfile::OwlRl`: full supported OWL 2 RL materialization (current behavior) including all rules in the enum and all violations in the audit.
- `ReasoningProfile::Rdfs`: restricted RDFS closure/profile. It MUST NOT return/claim OWL-only entailments as RDFS materialization. Because `reasonable` currently materializes full closure in one pass, implement profile restriction by **post-filtering** inferred triples/steps/violations to the RDFS-allowed rule set before certification/return.

RDFS-allowed rule IDs (exact):
- `PrpDom` (`prp-dom` / rdfs2)
- `PrpRng` (`prp-rng` / rdfs3)
- `PrpSpo1` (`prp-spo1` / rdfs7)
- `CaxSco` (`cax-sco` / rdfs9)
- `RdfsScoTrans` (`rdfs11-subClassOf` / rdfs11; already adapter extension)
- `ScmSpo` (`scm-spo`) — **INCLUDE**. Pure `rdfs:subPropertyOf` transitivity; conclusion predicate is `rdfs:subPropertyOf`; no OWL predicate in conclusion.
- `RdfsContainer` (`rdfs-container-membership` / rdfs container-membership axiomatic support; extension) — **INCLUDE**.
- `OwlUniverse` — **EXCLUDE** (OWL universe axioms, not RDFS).
- `ScmEqp1`, `ScmEqp2` — **EXCLUDE** (OWL `owl:equivalentProperty`-originated).
- All other rules — **EXCLUDE**.

Final RDFS allowlist (exact, complete):
```rust
fn is_rdfs_profile_rule(rule: &Owl2RlRuleId) -> bool {
    matches!(
        rule,
        Owl2RlRuleId::PrpDom
            | Owl2RlRuleId::PrpRng
            | Owl2RlRuleId::PrpSpo1
            | Owl2RlRuleId::CaxSco
            | Owl2RlRuleId::RdfsScoTrans
            | Owl2RlRuleId::ScmSpo
            | Owl2RlRuleId::RdfsContainer
    )
}
```
This is the locked decision (no implementer choice).

Also restrict violations under RDFS: no `CaxDwViolation`/OWL violation rules are emitted/returned in RDFS profile.

Implementation in `materialize_owl2_rl_with_proofs`:
- Compute full closure as today (needed because reasonable has no profile switch). Then:
  - If `profile == ReasoningProfile::Rdfs`:
    - filter `audited`/`steps` to steps where `is_rdfs_profile_rule(&st.rule)`.
    - rebuild inferred triple set from those steps' conclusions only (preserve deterministic order by conclusion, dedup).
    - filter violations to empty (or only RDFS-allowed violations if any ever added; none now).
    - recompute `inferred_len`/cap against filtered inferred set? Cap was already checked on full closure; keep that check (conservative). Also ensure no step premise references a filtered-out inferred triple: after filtering, run `topo_order_steps` over filtered steps with base_nt only; if any filtered step premise is an inferred triple not present in filtered conclusions, drop that step (and do not return its conclusion). Iterate to fixed point.
  - If `profile == ReasoningProfile::OwlRl`: unchanged.
- Certificate `profile` remains the requested profile.
- `materialization_summary()` must become honest:
  ```rust
  let restricts = matches!(self.certificate.profile, ReasoningProfile::Rdfs);
  format!(
      "profile={} materialization={} profile_restricts_closure={} inferred={} verified=true",
      self.certificate.profile.as_str(),
      if restricts { "rdfs" } else { "owl-rl" },
      if restricts { "true" } else { "false" },
      self.certificate.inferred_triple_count
  )
  ```

This changes existing tests in `src/rdf/reasoning.rs`:
- `proofs_profile_label_is_recorded` (around 2820): currently expects RDFS profile accepted and summary false later. Keep first assertion (`certificate.profile == Rdfs`) but also assert summary now contains `profile_restricts_closure=true` and `materialization=rdfs` for that RDFS run.
- `materialization_summary_is_operator_visible_and_honest` (around 3047): split/adjust: OwlRl case still expects `profile=owl-rl`, `materialization=owl-rl`, `profile_restricts_closure=false`. RDFS case expects `profile=rdfs`, `materialization=rdfs`, `profile_restricts_closure=true`.

### 4.3 New OWL 2 RL rules to add (exact)

Add to `Owl2RlRuleId` (Rust reasoning) and `KernelOwl2RlRuleId` (formal kernel), in this order at the end (to preserve existing numeric tags 0-29). New tags become 30-35:

| tag | enum variant | serde/as_str | min premises | semantics |
|---:|---|---|---:|---|
| 30 | `PrpFp` | `prp-fp` | 3 | `(?p rdf:type owl:FunctionalProperty) ^ (?x ?p ?y1) ^ (?x ?p ?y2), y1!=y2 => (?y1 owl:sameAs ?y2)`; if `y1==y2` no-op. Audit emits sameAs conclusion. |
| 31 | `PrpIfp` | `prp-ifp` | 3 | `(?p rdf:type owl:InverseFunctionalProperty) ^ (?x1 ?p ?y) ^ (?x2 ?p ?y), x1!=x2 => (?x1 owl:sameAs ?x2)`. |
| 32 | `PrpIrp` | `prp-irp` | 2 | violation: `(?p rdf:type owl:IrreflexiveProperty) ^ (?x ?p ?x) => inconsistency` (reported as `disjointness_violations`-style violation step; no inferred triple). |
| 33 | `PrpAsyp` | `prp-asyp` | 3 | violation: `(?p rdf:type owl:AsymmetricProperty) ^ (?x ?p ?y) ^ (?y ?p ?x) => inconsistency`. |
| 34 | `PrpPdw` | `prp-pdw` | 3 | violation: `(?p1 owl:propertyDisjointWith ?p2) ^ (?x ?p1 ?y) ^ (?x ?p2 ?y) => inconsistency`. |
| 35 | `ClsCom` | `cls-com` | 3 | violation: `(?c1 owl:complementOf ?c2) ^ (?x rdf:type ?c1) ^ (?x rdf:type ?c2) => inconsistency`. |

Notes:
- `prp-fp`/`prp-ifp` are entailment rules (produce `owl:sameAs`). They are NOT RDFS-profile rules.
- `prp-irp`/`prp-asyp`/`prp-pdw`/`cls-com` are inconsistency rules. Model them like `CaxDwViolation`: emit `DerivationStep` entries in `disjointness_violations` (or a renamed general `violations` vector — but keep field name `disjointness_violations` for backward compat and document it contains OWL inconsistency violations). Conclusion for violations: use canonical inconsistency marker triple `<urn:neurostrata:violation> <urn:neurostrata:violation#rule> "rule-id" .` is not RDF-valid in current shape; instead reuse existing pattern used by CaxDwViolation (`audit_disjointness_violations` currently emits `... rdf:type owl:Nothing`? Check implementation before coding). **Implementer instruction:** inspect `audit_disjointness_violations` around line 1960-2050 and reuse its exact conclusion form for all inconsistency rules.
- Add `Owl2RlRuleId::min_premise_count()` / `to_kernel_tag()` / `as_str()` matches.
- Add `KernelOwl2RlRuleId::ALL` array size from 30 to 36 and append variants in same order.
- Add `as_str`, `min_premise_count`/`expected_premise_count`, tag mapping, and any `match` exhaustiveness updates.

### 4.4 Audit/derivation support (exact)

In `src/rdf/reasoning.rs`:
- Add `audit_prp_fp(g, t)`, `audit_prp_ifp(g, t)` returning `Option<DerivationStep>` for `owl:sameAs` conclusions.
- Add `audit_irp_violations`, `audit_asyp_violations`, `audit_pdw_violations`, `audit_cls_com_violations` returning `Vec<DerivationStep>` and include them in `audit_disjointness_violations()` (or rename helper to `audit_owl_inconsistency_violations` but keep public behavior/field stable; easiest to extend existing function).
- Wire entailment rules into `audit_step()` with deterministic priority after existing sameAs/property rules and before/after as appropriate (add fixed priorities; do not rely on hash iteration). Suggested priorities: after `EqRepO`/before universe: `prp-fp=24a`, `prp-ifp=24b` — but use integer priorities; append at end before universe with explicit numbers (e.g. 30,31) while keeping universe last.
- Ensure `topo_order_steps`/proof verification accepts new rule tags.

### 4.5 `reasonable` / engine limitation handling

`reasonable::reasoner::Reasoner` may not natively emit prp-fp/prp-ifp sameAs entailments or the inconsistency rules. Therefore:
- For violation rules (`prp-irp/asyp/pdw/cls-com`): do **not** depend on reasoner to emit them; detect via audit graph over `base ∪ inferred` (same as cax-dw). This works regardless of reasoner.
- For `prp-fp`/`prp-ifp`: if reasoner does not emit the sameAs triple, add a deterministic post-pass in `materialize_owl2_rl_with_proofs` (RDFS profile excluded) that scans base+inferred for functional/inverse-functional patterns and injects missing sameAs conclusions, then re-runs audit fixpoint until no new conclusions. Bound by existing `max_inferred_triples` and fail closed on cap exceed. Mark rule id as prp-fp/prp-ifp in audit. This makes coverage real even when upstream reasoner omits it.

### 4.6 Tests (exact)

`src/rdf/reasoning.rs` tests:
- Update `proofs_profile_label_is_recorded` to assert RDFS summary has `profile_restricts_closure=true` and `materialization=rdfs`.
- Update `materialization_summary_is_operator_visible_and_honest`:
  - OWL RL case unchanged.
  - RDFS case: assert `profile=rdfs`, `materialization=rdfs`, `profile_restricts_closure=true`.
- Add `rdfs_profile_excludes_owl_only_entailments`: base contains `:p rdfs:domain :C . :x :p :y . :p a owl:SymmetricProperty .` Materialize under RDFS and OWL. OWL result contains symmetric entailment `:y :p :x .` (or equivalent) and/or certifies prp-symp; RDFS result contains domain/type entailment (`:x a :C`) but does NOT contain symmetric entailment and has no `PrpSymp` step.
- Add `prp_fp_generates_same_as_and_is_certified`: functional property + two values => sameAs inferred/certified.
- Add `prp_ifp_generates_same_as_and_is_certified`.
- Add `prp_irp_violation_detected` (self-loop on irreflexive property => disjointness_violations contains rule prp-irp).
- Add `prp_asyp_violation_detected`.
- Add `prp_pdw_violation_detected`.
- Add `cls_com_violation_detected`.

`src/formal_kernel.rs` tests:
- Extend rule-tag parity tests to include the 6 new rules and tag numbers 30-35.
- Assert `KernelOwl2RlRuleId::ALL.len() == 36`.
- Assert min premise counts for new rules.

`proofs/NeuroStrata/DerivationCertificate.lean`, `proofs/Main.lean`, and `tests/lean_parity_test.rs`:
- Update `inductive Owl2RlRuleId`, `Owl2RlRuleId.asStr`, `minPremiseCount`, and `ruleFromTag` in `proofs/NeuroStrata/DerivationCertificate.lean` to include `prpFp` (tag 30, `"prp-fp"`, minPremiseCount 3), `prpIfp` (tag 31, `"prp-ifp"`, minPremiseCount 3), `prpIrp` (tag 32, `"prp-irp"`, minPremiseCount 2), `prpAsyp` (tag 33, `"prp-asyp"`, minPremiseCount 3), `prpPdw` (tag 34, `"prp-pdw"`, minPremiseCount 3), and `clsCom` (tag 35, `"cls-com"`, minPremiseCount 3).
- Update the `for rule in [...]` loop at `proofs/Main.lean:328` to append `.prpFp, .prpIfp, .prpIrp, .prpAsyp, .prpPdw, .clsCom`.
- Update `tests/lean_parity_test.rs:1141, 1686` expected `DERIVATION_STEP` count from `60` (`30 * 2`) to `72` (`36 * 2`), and verify `lake --dir proofs build` and `cargo test --test lean_parity_test` pass!
- In `src/semantic_eval/competency.rs:317`: replace hardcoded `"full_owl2_rl".to_string()` with:
  ```rust
  rule_selection: if matches!(profile, ReasoningProfile::Rdfs) {
      "rdfs_restricted".to_string()
  } else {
      "full_owl2_rl".to_string()
  },
  ```
  and update `rdfs_profile_is_metadata_only` at `src/semantic_eval/competency.rs:1026-1039` to assert `m.rule_selection == "rdfs_restricted"` while keeping the test function name `rdfs_profile_is_metadata_only` unchanged so `eval/registry.json` stays 100% in sync!

## 5. Files/components to change (exact)

| File | Change |
|---|---|
| `src/rebac.rs` | Add `current_authenticated_principal()`, `resolve_mcp_principal()`, trim delegated principal in `resolve_principal()`, update/add tests. |
| `src/config.rs` | Add `default_principal: Option<String>` (serde default). |
| `src/daemon.rs` | Add `request_authenticated_principal(headers)`; plumb header into MCP/REST handlers that need principal; keep auth_middleware rules intact. |
| `src/server.rs` | Replace hardcoded `"admin"` in resolve_principal/handle_*_with_auth call sites; add principal-aware MCP request entry (`handle_mcp_request_with_principal`) and thread through. |
| `src/handlers/taxonomy.rs` | Use authenticated principal helper / add `_with_auth` wrapper. |
| `src/graph_read/locate.rs` | Same. |
| `src/graph_read/diff_tour.rs` | Same. |
| `src/telemetry/insights.rs` | Same. |
| `src/rdf/shacl.rs` | Add `project_memory_payload_to_turtle`; call W3C SHACL validation from `validate_memory`; add tests. |
| `src/rdf/ontology.rs` | Make `shacl_validate`/`validate_strict_post_image` include W3C SHACL for embedded and custom shapes; dedupe violations. |
| `src/rdf/reasoning.rs` | Make RDFS profile restrict closure honestly; add prp-fp/ifp/irp/asyp/pdw/cls-com rule IDs, audit, violation handling, summary honesty; update tests. |
| `src/formal_kernel.rs` | Add 6 rule variants/tags/min-premise counts; update tests/parity. |
| `proofs/NeuroStrata/*.lean` (only if enumerations exist) | Mirror new rule tags/names. |
| tests (`tests/shacl_validation_test.rs`, any affected graph-read tests) | Add/adjust assertions per above. |

## 6. Errors / edge cases

- Missing/empty `NEUROSTRATA_PRINCIPAL` falls back as specified; never panic.
- Config load failure in `current_authenticated_principal()` is fail-soft to env/strict/default behavior.
- `X-NeuroStrata-Principal` with invalid UTF-8: ignore header, use base principal.
- Non-admin base + header attempting escalation/lateral move: ignore header, keep base principal.
- Admin base + whitespace-only client principal: resolve to admin.
- SHACL projection must escape Turtle string content; untrusted metadata/content must not break Turtle syntax.
- W3C SHACL runtime/parse errors for embedded shapes become `shacl.runtime` violations (fail closed) because embedded shapes are expected valid.
- Custom shape W3C validation error: fail closed with `shacl.runtime` violation.
- RDFS profile filtering must not return uncertified inferred triples; certification/digest runs on the returned filtered certificate.
- New violation rules must not panic on malformed terms; skip malformed triples.
- `prp-fp`/`prp-ifp` must not emit sameAs when values/subjects are identical (no self-loop noise beyond existing eq-sym handling).

## 7. Security / privacy

- Closes the principal-spoofing bypass by binding default principal to process/auth context instead of hardcoded admin.
- Preserves admin delegation only when authenticated principal is admin.
- No new secrets logged; do not log bearer/operator tokens. Principal values may be logged only at debug where existing code already logs principal context.
- SHACL projection operates on in-memory payload only; no external network.

## 8. Acceptance criteria

- No production handler in `src/server.rs`, `src/handlers/taxonomy.rs`, `src/graph_read/locate.rs`, `src/graph_read/diff_tour.rs`, `src/telemetry/insights.rs` uses `resolve_principal("admin", ...)` or passes `"admin"` as authenticated principal to action/scenario/object_view handlers.
- `resolve_mcp_principal`/`current_authenticated_principal` exist and are used by MCP entrypoints.
- Daemon respects `X-NeuroStrata-Principal` only for admin-authenticated delegation; non-admin cannot escalate.
- `validate_memory` and `OntologyIndex::shacl_validate`/`validate_strict_post_image` execute real W3C SHACL validation over projected Turtle for embedded shapes (and custom shapes when loaded), while preserving existing legacy violation fields/messages.
- RDFS profile no longer claims full OWL-RL unrestricted closure; summary and returned certificate are honest and filtered.
- New OWL 2 RL rules `prp-fp`, `prp-ifp`, `prp-irp`, `prp-asyp`, `prp-pdw`, `cls-com` are present in reasoning + formal kernel + audit/violation handling with tests.
- `cargo test --lib rebac -- --nocapture` passes.
- `cargo test --lib rdf::shacl -- --nocapture` passes.
- `cargo test --lib rdf::reasoning -- --nocapture` passes.
- `cargo test --lib formal_kernel -- --nocapture` passes.
- Relevant integration tests for shacl/graph_read/daemon compile and pass.

## 9. Focused verification commands

```bash
cargo test --lib rebac -- --nocapture
cargo test --lib rdf::shacl -- --nocapture
cargo test --lib rdf::ontology -- --nocapture
cargo test --lib rdf::reasoning -- --nocapture
cargo test --lib formal_kernel -- --nocapture
cargo test --test shacl_validation_test -- --nocapture
cargo test --lib graph_read::locate -- --nocapture
cargo test --lib graph_read::diff_tour -- --nocapture
cargo test --lib telemetry::insights -- --nocapture
cargo test --lib daemon -- --nocapture
```

(If CI uses different target names, run equivalent filtered tests; do not skip failures.)

## 10. Implementation notes for the implementer (non-optional)

- Do not rename existing public MCP argument field `principal`; it remains the client-requested principal. The fix is the authenticated-principal binding, not removing the field.
- Do not break `handle_action_with_auth`/`handle_scenario_with_auth`/`handle_object_view_with_auth` signatures except adding defaulting wrappers as needed.
- Keep `validate_memory` deterministic and side-effect free (no store/daemon access).
- When adding new reasoning rules, update every exhaustive `match` in both `src/rdf/reasoning.rs` and `src/formal_kernel.rs`.
- Do not leave any new rule "documented but not audited". If a rule is added to enums, it must be reachable by audit/violation detection and covered by tests.
