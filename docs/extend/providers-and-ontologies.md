# Custom Providers, Ontologies & Action Packs

## Custom `Embedder` & `VectorStore` Implementations

The `Embedder` trait is the pluggable interface for embedding generation. Implementations must provide:

- `fn embed_text(&self, text: &str) -> Vec<f32>` — embed a single string
- `fn embed_batch(&self, texts: &[&str]) -> Vec<Vec<f32>>` — batch embedding

### Degradable batch embedding

`embed_batch` is all-or-nothing: one refused input fails the batch. A provider that can refuse a _single_ input (an oversized or malformed item answered with `400`/`413`) instead implements the optional seam

- `async fn embed_batch_degradable(&self, texts: &[String]) -> Result<BatchEmbedOutcome>` — a batch embed that may degrade item by item

`BatchEmbedOutcome` carries one entry per input, in input order: `embeddings` holds `Some(vector)` for every item that landed and `None` for every item the provider refused, and `warnings` holds the reasons. The default implementation of the seam delegates to `embed_batch` and never degrades, so an existing embedder keeps working unchanged; a provider that overrides it reports the refusal instead of costing the whole generation. A caller must not store a placeholder for a refused item: a zero vector would poison every cosine distance it is later compared against.

The remote provider additionally bounds each request (at most 64 inputs and at most 32 KiB of text) and halves a request the provider refuses down to the offending items, so one bad input costs one warning rather than the batch.

The `VectorStore` trait is the pluggable interface for vector persistence and similarity search. Implementations must provide:

- `fn insert(&mut self, id: &str, vector: &[f32]) -> Result<()>` — upsert a vector
- `fn search(&self, query: &[f32], limit: usize) -> Result<Vec<(String, f32)>>` — nearest-neighbor search
- `fn delete(&mut self, id: &str) -> Result<()>` — remove a vector
- `async fn list(&self, namespace: &str, user_id: Option<&str>, memory_type: Option<&str>) -> Result<Vec<SearchResult>>` — list every row, optionally filtered by user and memory type, with the filters pushed into the store's query rather than applied in Rust, so a large namespace is not deserialised whole to answer a filtered listing (R15)
- `async fn search_with_domain(&self, request: DomainSearchRequest<'_>)` — the domain-filtered search behind `neurostrata_search_memory` in `hybrid` and `vector` modes. `request.principal` names who the search reads for: leave out every row that principal may not read (`crate::rebac::can_read_memory`) before cutting the page. The trait default asks `search` for up to four times the limit (at most 256 more rows), drops unreadable rows, then cuts to the limit, and reports `incomplete` when the fetch filled and fewer readable rows than the limit remain; internal callers that see every row pass `"admin"`. The outcome's `window_filled` (`neurostrata_task_setup`'s similarity check reads it and `incomplete` on every store; task context reads them only on the built-in LadybugStore for now) says the last fetch came back full, so rows past it were never read: a caller that drops rows after the search (retired, archived or other classes) and finds its page short widens its own fetch when it is set (the task context does), and `incomplete` drives the reply's `search_scan` line; the task context also widens when it is set.

`generation_nodes(namespace, generation)` returns the ids of every node in a staging generation, a storage-level primitive for generation-scoped filtering and tests. Its default returns nothing, so a backend without generation support answers empty rather than erroring.

`active_generation_snapshot(namespace)` is a REQUIRED method: it returns one sorted `(source_key, active_generation, publication_version)` entry per active source pointer. The publication version changes on every write that moves the pointer (publish, advance CAS, rollback/abort restore, and a recovery advance that actually moves it), so an A→B→A flip that restores the same generation number is still detected; a recovery pass that only reconciles leftovers moves the legacy alias, not this pointer, and leaves the stamp alone. A backend that cannot read a pointer (an unreadable or negative generation, a missing source key on an active row, a missing or nonpositive stamp, or no row-pinned support at all) must return an error, never synthesize version-0 rows or skip the source; a generation of exactly zero is an explicit no-pointer row and is omitted. A namespace that genuinely has no staged ingestion returns an explicit empty vector: callers report that as "inapplicable" rather than "skipped", while an error blocks. The AC4 completion precheck and the doctor's bracketed row read both pin their read with this snapshot.

`publish_generation_cas_versioned(..., expected_version, ...)` honors the version or fails closed. A non-zero `expected_version` on a store that inherits the trait default is refused rather than silently routed to the generation-only compare-and-swap; `expected_version` of zero is the explicit no-constraint path used by legacy callers. A store that wants versioned callers must override the method, so no backend can claim ABA protection it does not provide.

`get_many(namespaces, ids)` returns the payloads of the rows with those ids in those namespaces, without their vectors, and leaves out ids with no row. Its default reads them one by one with `get`; a backend that can answer in one query should override it, as `LadybugStore` does. `get_snapshot` uses it to leave retired rules out of the session file's task block, and lexical snapshot continuations use it to recheck current visibility and access controls before rendering each page.

`reconcile_contains_parents(namespace, child, keep)` deletes every `extractor = 'upsert'` `CONTAINS` edge from a parent into `child` in `namespace` whose parent id is not in `keep`, with both endpoints scoped to `namespace`, and retires the child's stale `edge_sources` citations for removed parents; a task parent move/retry therefore converges on the declared parent set without touching the kept parent's other edges or cross-namespace edges. It returns the number of edges deleted, and the trait default is a no-op for stores without a graph projection (ns-828).

`list_marked_registry_rows(namespace, limit)` is the bounded candidate lookup for relocated or metadata-marked registry rows: `LadybugStore` answers it with one scoped query ordered by id, and the trait default returns an error instead of falling back to a full-namespace scan or a silently empty mask, so a store serving registry lookup must override it. `list_task_row_candidates(namespace, keep_id, limit)` is the same bounded-candidate contract for task rows used by `related_rulings`: it returns at most `limit` task rows besides `keep_id`, plus `keep_id` itself first when it exists; `LadybugStore` overrides it with one scoped query, and the trait default errors rather than falling back to a full-namespace task listing or a silently empty set.

Two optional methods let a store find task rows near a vector. The `Task` scope means live task rows that are not done; `task_create` uses it to list similar unfinished tasks, and a store that refuses it gives that list's fixed error instead. The trait defaults of `nearest_page_by_raw_distance`, `nearest_by_raw_distance` and `find_active_exact_content` answer the `Task` scope with `TASK_LOOKUP_UNSUPPORTED`. A store that overrides one of them must refuse the `Task` scope itself unless it serves it. `LadybugStore`'s exact-content lookup has no task filter and refuses the `Task` scope the same way. The task-row re-read runs the same embedding identity check as the lookup.

- `nearest_page_by_raw_distance(...)` returns a `RawDistancePage`: the candidates in raw-distance order (Euclidean, not squared), each with its `stored_norm` (filled for the `Task` scope; 0 for a row stored with an all-zero vector, which a caller dividing by it must skip), and `exhausted` when the store has nothing further for the query: the store's own fetch came back short of its cap and the row limit did not cut the page, so a page can be exhausted at exactly the limit. With `limit: 0` the page is empty and not exhausted whenever a row exists. The `Task` scope is unsupported by default; other scopes answer through `nearest_by_raw_distance` as a page that is not exhausted. An override must not delegate back to a `nearest_by_raw_distance` that calls it.
- `task_row_still_eligible(namespace, id)` re-reads one task row by exact id, in one store turn, under the same filters as the `Task` scope lookup, and answers `None` when the row is missing or filtered out. One difference: `LadybugStore`'s lookup also drops, in its query, a task whose metadata holds the done-status text under another key; the re-read checks only the task's own status and returns it. The default errors with `TASK_LOOKUP_UNSUPPORTED`.

`src/traits.rs` holds the meaning-rank helpers that hybrid search shares. `LadybugStore` records each direct match's vector rank on its `DirectMatch` evidence as a `MEANING_RANK_PREFIX` derivation (`meaning-rank:3`). `reserve_normative_and_expansion_slots` keeps the `MEANING_KEPT` (two) best ranks among the rows it receives (the candidates the search fetched, after the request's filters), and tags them `MEANING_TOP_DERIVATION`; the page it returns stays in blended-score order, so a kept row is guaranteed a place but not the first one; `meaning_rank`, `is_meaning_top` and `put_meaning_kept_first` read them back, and `evidence_without_ranking` drops them from evidence a reply serializes whole. `put_meaning_kept_first` moves the two best-ranked rows of a page to the front, and the other rows keep their relative order behind them; it takes no filter, since its one caller (task context) filters before it. `is_ranking_derivation` marks both strings as internal, and the search handler and chat leave them out of what they show. A custom store that records no rank gets the slot quotas exactly as before, and its pages are cut by blended score.

`LexicalSearchOutcome` describes a bounded lexical candidate scan. Its `incomplete` flag signals that the bounded scan could not complete, whether because a candidate fetch filled its window or another scan bound prevented completion; a short, fully examined fetch is exhausted. `next_offset` is a backend-specific examined-candidate diagnostic position, not a returned-row count or the public MCP continuation contract. Public continuation is explicitly snapshot-based: the MCP layer freezes the filtered ranking and continues with an opaque `snapshot` plus `offset`, so custom stores do not expose backend cursor internals and concurrent writes cannot shift page boundaries.

`list_metadata_containing(namespace, needle)` returns the rows whose stored metadata text contains `needle`, a superset of the rows that name it in some field; the caller checks the field itself. Its default lists the whole namespace; `LadybugStore` narrows in the engine, as it does for `list_pinned`. `task_claim` and `task_get` use it to find the memories tied to a task by id.

Two more reads have a default built on `list` that filters in memory: `list_excluding_types(namespace, exclude, unless_metadata_mentions)` (every row except the given memory types, keeping a row of those types whose metadata mentions one of the given keys, in `list` order) and `list_unqualified_ingested` (ingested rows whose id does not carry the namespace). A backend that can filter in its query engine should override them, as `LadybugStore` does. `get_snapshot` uses the first to skip the ingested code graph and event log, and the second for the migration notice. `list_typed_pairs(pairs)` returns, for each `(namespace, memory_type)` pair in the order given, the rows `list(namespace, None, Some(memory_type))` would; its default calls `list` once per pair. `LadybugStore` overrides it with one store turn and one scan (plus a shadow check per type when generation-scoped rows are listed, which may run more than one query, as in `list`), which the guard uses to read its tasks and rules in one read.

`GraphRead::memories_for_file` returns the active `rule`, `fact` and `procedure` memories that govern a file, a symbol or its ancestors and, ranked below them, the memories that cite the file in `refs`, `locations` or `location` without a link to it (`GraphMatchKind::CitesFile`). A backend that implements `GraphRead` returns both kinds.

Stores that project edges into a graph additionally implement the optional seam

- `async fn reconcile_declared_edges(&self, namespace: &str, id: &str, rel_type: &str, keep: &[String]) -> Result<usize>` — retire the edges this store materialised from a previous declaration of `rel_type` whose target is not in `keep`

The default implementation is a no-op, so a vector-only backend is unaffected. `LadybugStore` implements it as a delete over edges stamped `extractor = 'upsert'`; mention-detector and hand-authored edges are never candidates, and an empty `keep` retires every declared edge. The vault importer calls it before each head's upsert so a removed WikiLink cannot survive as a stale `RELATES_TO` relationship; ordinary upserts that do not declare a link set are never reconciled implicitly.

A second optional seam rebinds edges without rewriting the head:

- `async fn rebind_declared_edges(&self, namespace: &str, id: &str, rel_type: &str, declared: &[String], keep: &[String]) -> Result<usize>` — materialise any missing outgoing `rel_type` edges to `keep`, then reconcile the rest; `declared` is the importing note's declaration list, positionally aligned with `keep`

The default is again a no-op. `LadybugStore` creates edges under the same `extractor = 'upsert'` provenance as an upsert would, stamps each replacement edge's `metadata.edge_sources` entry through the same builder `upsert` uses (declaration index, declared and resolved targets, evidence id), and then runs `reconcile_declared_edges`. Content, identity metadata and history stay untouched; only the citation lists change. The vault importer uses it only for an unchanged declarer whose preferred exact target arrived in that import, so a byte-identical note can follow a newly named target without minting a content version and without losing the live edge's reference.

### Reserved ingest namespaces

A namespace whose name begins with `crate::traits::INTERNAL_INGEST_STAGE_PREFIX` (`__neurostrata_ingest_stage__`) belongs to the internal staging machinery. `is_reserved_ingest_destination(namespace)` reports whether a destination is reserved, and directory ingest refuses one before it normalizes a node set, probes the directory (including a `dry_run` preview), embeds anything or opens a staging generation. The ingest-jobs layer, SCIP ingest and bounded classification apply the same predicate before they canonicalize a path, read the index or validate a batch, and the CLI applies it before it can clear stored rows. A staging namespace is therefore never a valid project destination, and refusing it early costs no work.

Three further optional seams govern staged publications. `async fn publish_generation_cas(&self, namespace, source_key, expected, target, pending) -> Result<Option<u64>>` must compare the active pointer with `expected` and flip it in one write turn, returning the generation actually displaced (`None` when a newer publication landed first, so neither a stale publisher nor a stale roll-back replaces the newer tree) and applying `pending` as the relink marker on the resulting pointer. A default read-then-publish is deliberately absent because it can overwrite a concurrent publish. `async fn supports_atomic_publication(&self) -> bool` is the migration seam: it defaults to `false`, and ingest then publishes through the unconditional `begin_generation` / `publish_generation` methods instead of calling the CAS seam. That fallback is safe for a single writer, which is the documented contract for a custom vector-only backend; a backend serving concurrent writers MUST override both `supports_atomic_publication` (return `true`) and `publish_generation_cas`, otherwise one publication can replace another's tree. The comparison and flip must be a single database-atomic conditional write, and the pointer's stored namespace and source key must be checked on every use because `::` is legal in a namespace and lookalike owner pairs share the derived pointer key. `async fn relink_committed_for(&self, namespace, source_key, generation) -> Result<bool>` reports whether that generation's relink committed, so a caller that only saw a write timeout can tell a completed relink from a missing one; the default is `false`, and `LadybugStore` bounds the probe by the store write deadline. `async fn recover_pending_relink(&self, namespace, source_key) -> Result<usize>` finishes a relink left pending by a crash after publication but before edge materialisation; the default is a no-op, and `LadybugStore` replays the declarations against the active generation while refusing a lookalike owner even when the marker is clear.

`any_metadata_contains(namespaces, memory_types, needle)` is optional. It answers whether any row of those types in those namespaces has stored metadata text containing `needle`. The guard no longer calls it: its four rule listings are the enforcement reads, so a stale negative answer cannot skip a listing. A store that implements it must never answer `Some(false)` while a matching row's metadata, written out as JSON text, contains `needle`; a false `Some(true)` only costs a listing.

Machine-made records written by the event bus, such as the guard's `guard_event` audit rows and the export freshness flag, go through two more optional seams:

- `async fn append_record(&self, namespace: &str, id: &str, vector: Vec<f32>, payload: MemoryPayload) -> Result<()>` — write one new row under a fresh id
- `async fn put_record(&self, namespace: &str, id: &str, vector: Vec<f32>, payload: MemoryPayload) -> Result<()>` — write a row under a fixed id: update it in place when this namespace owns it, create it when no row has the id

`append_record` defaults to `get`, refusing an existing id, then `upsert`; `put_record` defaults to `upsert`. That default refusal is best-effort, not atomic: two concurrent appends under one id can both pass the existence check and the second overwrites the first. If the existence check errors, the default fails closed and writes nothing -- it cannot prove the id free. A store that must uphold the refusal under concurrency overrides `append_record` with one atomic turn. `LadybugStore` writes each in one write turn, with the same facet stamping and lexical document as `upsert` but without its pre-write reads (ontology refresh, legacy-alias lookup, symbol list) and without mention detection on the text; an update in place removes the row's old mention-detector links. An override must never overwrite a row through `append_record` (`CREATE` refuses an existing id) and never move or touch another namespace's row through either. Both refuse what `upsert` would resolve first: edge fields, `topology`, `domain`, `mentions`, `action_type` rows and the namespace registry row.

Both traits are generic over storage backend. The default implementation uses a local in-memory store; custom implementations can target GPU-accelerated indexes or distributed stores.

## Custom `JudgmentProvider` Adapters

The `JudgmentProvider` trait is the pluggable interface for domain-specific judgment logic. Implementations must provide:

- `fn judge(&self, context: &JudgmentContext) -> JudgmentResult` — return a typed judgment

Judgment providers are used in retrieval ranking, entity resolution, and action validation. They can be stacked in a pipeline where multiple providers contribute to the final decision.

## Domain Ontologies & Kinetic Action Packs

A **kinetic action pack** is a named collection of `ActionTypeDefinition` JSON schemas that can be registered with the `neurostrata_action` tool. A pack defines:

- `slug` — unique action type identifier
- `required_role` — minimum ReBAC role required to apply the action
- `parameters` — typed parameter schema with finite bounds
- `submission_criteria` — preconditions for submission
- `effects` — the staged writes (`SupersedeMemory`, `UpsertMemory`, `SetTwinState`, `LinkEdge`, `TransitionTask`)

Action packs are domain-scoped: a pack for a physical-asset domain can coexist with a pack for a code-review domain in the same namespace without conflict. The `neurostrata_action define` command validates an `ActionTypeDefinition` and stores it as a `memory_type = "action_type"` row, refreshing the namespace's `OntologyIndex`.

## Kernel Data Ports: `TaskStore` & `OntologyStore`

The central agentic kernel consumes the serving layer through two narrow async ports (`Send + Sync` public traits in `src/traits.rs`, spec §3.1), so the kernel can be wired to any backend that implements them:

- `TaskStore` — read-only task surface for the kernel's executive port. `load_task_row(namespace, task_id) -> Result<Option<MemoryPayload>>`; `list_task_rows(namespace) -> Result<Vec<TaskSummaryRow>>`; `count_extracted_memories_for_task(namespace, task_id) -> Result<usize>` (the Lock 2 extraction count over `metadata.extracted_from`, excluding the task row itself).
- `OntologyStore` — typed memory listing and scoped writes for the kernel's ontology port. `list_memories_by_types(namespace, memory_types) -> Result<Vec<(String, MemoryPayload)>>` and `get_memory_by_id(namespace, id) -> Result<Option<MemoryPayload>>` for reads, `put_scoped_memory(namespace, id, payload) -> Result<()>` for scoped writes.

Both ports are implemented by `LadybugStore` (the default backend); the kernel holds them as `Arc<dyn ...>` trait objects rather than reaching into the concrete store, and custom storage backends in the kernel's `VectorStore` path implement the same contracts.

Both ports are documented executive-port surface (`TaskSummaryRow { id, payload }` included, spec §3.2.2 in `docs/features-api/agent-kernel-and-data-connectors.md`). `TaskStore` has no production caller in the binary yet — the daemon exposes tasks through its task tools — so its task-store round-trip tests are currently the only consumers; the port stays because it is the kernel's task-ledger contract, not test scaffolding.

## Verification Note — Rust Edition 2024

The workspace moved from Rust edition 2021 to edition 2024. The provider and
kernel-port traits above (`Embedder`, `VectorStore`, `JudgmentProvider`,
`TaskStore`, `OntologyStore`) keep their exact signatures, so out-of-tree
implementations compile unchanged. `src/traits.rs` differs by the reformat alone.
