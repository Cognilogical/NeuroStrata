// Increase recursion limit for large JSON literals in tools/list
#![recursion_limit = "512"]

mod attempt;
mod bench;
mod buffer;
mod community;
mod compression;
mod config;
mod connectors;
mod context;
mod crash;
mod daemon;
mod daemon_addr;
mod diagnostic;
mod did;
mod digital_twin;
mod doc_gate;
mod domain;
mod embed;
mod events;
mod formal_kernel;
mod fts;
mod gliner;
mod graph_read;
mod graphql;
mod guard;
mod handlers;
mod ingest_jobs;
mod ingest_watch;
mod judgment;
mod kernel;
mod kge;
mod laya;
mod learning;
mod lexical;
mod mention;
mod model_choice;
mod model_downloader;
mod multimodal;
mod ontology_grounding;
mod parser;
mod paths;
mod procmem;
mod rag_chat;
mod rdf;
mod rebac;
mod recall_metrics;
mod receipts;
mod registry;
mod retention;
mod root_audit;
mod root_marker;
mod search;
mod secrets;
mod semantic_eval;
mod server;
mod setup;
mod source_context;
mod storage;
mod store;
mod streaming;
mod synaptic_mesh;
mod task;
mod telemetry;
#[cfg(test)]
mod test_support;
mod time_series;
mod tools;
mod traits;
mod util;
mod vault_ld;
mod workflow;

use crate::traits::SearchResult;
use crate::traits::VectorStore;
use anyhow::Context;
use clap::{Parser, Subcommand};
use config::Config;
use embed::build_embedder;
use std::sync::Arc;
use store::LadybugStore;

#[derive(Parser, Debug)]
#[command(name = "neurostrata-mcp")]
#[command(about = "🧠 NeuroStrata — MCP Server & CLI Engine", version)]
struct Cli {
    /// Loopback host:port for the daemon and the clients that talk to it.
    #[arg(long, global = true, value_name = "HOST:PORT")]
    addr: Option<String>,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Start NeuroStrata in daemon-only mode
    Daemon {
        /// Record the memory growth log and sampler (`~/.config/neurostrata/memory-growth.log`).
        /// Off by default; `NEUROSTRATA_PROFILE=1` does the same for a daemon an IDE starts.
        #[arg(long)]
        profile: bool,
    },

    /// List all active namespaces
    Namespaces,

    /// List all memories in a given namespace
    List {
        /// The target namespace
        namespace: String,
    },

    /// Ingest a directory of code symbols into a namespace
    Ingest {
        /// The directory path to ingest
        dir: String,

        /// The target namespace
        namespace: String,

        /// Optional path to the parser schema JSON file
        schema_path: Option<String>,

        /// Preview ingestion without writing to the store or downloading models
        #[arg(long)]
        dry_run: bool,

        /// Dry-run mode: "estimate" or "presort"
        #[arg(long, default_value = "estimate")]
        dry_run_mode: String,
    },

    /// Ingest a compiler-produced SCIP protobuf index (.scip) into a namespace
    #[command(name = "ingest-scip")]
    IngestScip {
        /// Path to the .scip protobuf index file
        scip_path: String,

        /// The target namespace
        namespace: String,
    },

    /// Export the memory graph to a JSON file
    #[command(name = "export-graph")]
    ExportGraph {
        /// Output path for the JSON graph export
        out_path: Option<String>,

        /// Select the registered source marker for the default output path
        #[arg(long)]
        source_id: Option<String>,

        /// Leave superseded (retired) memories out of the export entirely
        #[arg(long)]
        exclude_superseded: bool,

        /// Include tombstoned (archived) memories in the export. Archived
        /// rows are hidden by default; this is the audit / second-look
        /// escape hatch, the same shape `include_archived` carries on
        /// search and snapshot.
        #[arg(long)]
        include_archived: bool,

        /// Clear export-freshness dirty flags before exporting
        #[arg(long)]
        clear: bool,
    },

    /// Repair namespace hygiene (source, dangling refs, endpoint mismatches)
    RepairHygiene {
        /// The namespace to repair (optional when --all is passed)
        namespace: Option<String>,

        /// Repair all namespaces in the database
        #[arg(long)]
        all: bool,
    },

    /// Delete a memory from a namespace by ID
    Delete {
        /// The target namespace
        namespace: String,

        /// The memory ID to delete
        id: String,
    },

    /// Archive a memory by ID: tombstone it, keeping its content
    ///
    /// Not `delete`. Archiving merges `archived: true` into the row's own
    /// metadata, so the content, the id and the provenance survive the exact
    /// moment someone stops trusting it. It goes through the same handler as
    /// the `neurostrata_archive_memory` tool, so the two cannot disagree
    /// about what "archived" means.
    Archive {
        /// The namespace the memory is in
        namespace: String,

        /// The memory ID to archive
        id: String,
    },

    /// Run the longitudinal benchmark suite and emit a JSON performance receipt
    Bench {
        /// Benchmark suite to run
        #[arg(long, default_value = "all")]
        suite: crate::bench::BenchSuite,
        /// Number of iterations per suite
        #[arg(long, default_value_t = 5)]
        iterations: usize,
        /// Optional path to write the pretty JSON receipt
        #[arg(long)]
        output: Option<std::path::PathBuf>,
        /// Optional path to a previous receipt for regression comparison
        #[arg(long)]
        baseline: Option<std::path::PathBuf>,
        /// Maximum allowed regression percentage
        #[arg(long, default_value_t = 20.0)]
        max_regression_pct: f64,
        /// Exit non-zero when regression exceeds threshold
        #[arg(long)]
        fail_on_regression: bool,
        /// Optional namespace to record latency samples into TimeSeriesStore
        #[arg(long)]
        record_metrics: Option<String>,
    },

    /// Run offline semantic competency and four-arm retrieval evaluation gate
    #[command(name = "semantic-eval")]
    SemanticEval {
        /// Strict competency fixture path
        #[arg(long)]
        competency: std::path::PathBuf,
        /// Strict retrieval fixture path
        #[arg(long)]
        retrieval: std::path::PathBuf,
        /// Number of measured iterations (warmup excluded); must be >= 3
        #[arg(long, default_value_t = 3)]
        iterations: usize,
        /// Optional path for the strict JSON evidence receipt
        #[arg(long)]
        output: Option<std::path::PathBuf>,
        /// Exit nonzero on any validation, execution, or gate failure
        #[arg(long)]
        check: bool,
    },

    /// Report what the thalamic bus has done since the daemon started
    ///
    /// Reads the running daemon's bus: the pulses are emitted by the daemon
    /// that owns the store, so a bus built here would count nothing and
    /// answer with zeros meaning "no daemon" rather than "an idle bus".
    #[command(name = "bus-metrics")]
    BusMetrics,

    /// Move a memory into another namespace, by ID
    ///
    /// Destructive: it copies the row and then deletes the original, so it is
    /// a CLI command rather than an MCP tool. `doctor` prints one of these per
    /// id when two spellings of a project need merging.
    Move {
        /// The namespace the memory is in now
        source_namespace: String,

        /// The memory ID to move
        id: String,

        /// The namespace to move it into
        target_namespace: String,
    },

    /// Add a new memory to a namespace
    Add {
        /// The target namespace
        namespace: String,

        /// The memory type (e.g. symbol, text)
        memory_type: String,

        /// The memory content string
        content: String,

        /// Optional physical location metadata
        location: Option<String>,
    },

    /// Stop a running daemon so it checkpoints before exiting
    Shutdown,

    /// Fetch a pinned Laya ONNX model bundle (checksum-verified, supply-chain protected)
    Laya {
        /// Model identifier to fetch (e.g., v1.11.1)
        model: Option<String>,
        /// Target bundle directory (default: artifacts/laya-bundle)
        #[arg(long)]
        out_dir: Option<String>,
    },

    /// Report what an upgrade left inconsistent, changing nothing
    /// Report what an upgrade left inconsistent, changing nothing. Scoped and
    /// labeled: `--namespace <ns>` for one project, omitted = every namespace
    /// with each finding line carrying its own label (guinea-pig BUG-9).
    Doctor {
        /// Limit the report to one namespace (default: all namespaces)
        #[arg(long)]
        namespace: Option<String>,
    },

    /// Migrate legacy tilde-escaped taxonomy thesis/concept row IDs to DR-2-safe
    /// canonical IDs (#468). Idempotent; retires legacy rows atomically.
    MigrateTaxonomyIds {
        /// Limit migration to one namespace (default: all namespaces)
        #[arg(long)]
        namespace: Option<String>,
        /// Report what would change without writing
        #[arg(long)]
        dry_run: bool,
    },

    /// Run an external plugin or helper, explicitly
    ///
    /// This used to happen implicitly for any unrecognised subcommand, which
    /// meant a typo executed whatever it named. Ask for it by name instead:
    ///   neurostrata-mcp run my-plugin --flag value
    Run {
        /// The program to execute
        program: String,

        /// Arguments passed to it unchanged
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// Write a snapshot of the database to a directory (checkpointed file copy)
    Backup {
        /// Directory to write the backup into. Must not already exist
        dir: String,

        /// Copy the database and WAL files directly without opening or checkpointing the store
        #[arg(long)]
        no_open: bool,
    },

    /// Report daemon and store state without touching anything
    ///
    /// Exit 0: a healthy daemon is serving. Exit 1: no daemon and the lock is
    /// free -- safe to start one. Exit 2: the lock is held but nothing answers;
    /// a daemon is busy or finishing, so do not start another. Exit 3: the
    /// daemon is running an older/stale build (its probe handshake did not
    /// match), so it should be shut down and restarted.
    Status,

    /// Rebuild a database from a backup, into a file that does not exist yet
    Restore {
        /// Directory a backup was written to
        dir: String,

        /// Where to build the restored database. Defaults to the configured
        /// db_path, which must not already exist
        #[arg(long)]
        into: Option<String>,
    },

    /// Edit an existing memory
    Edit {
        /// The target namespace
        namespace: String,

        /// The memory ID to edit
        id: String,

        /// The new namespace to move/save to
        new_namespace: String,

        /// The new content
        content: String,

        /// The new location
        location: String,
    },

    /// Update metadata on an existing memory without changing its ID
    #[command(name = "set-metadata")]
    SetMetadata {
        /// The target namespace
        namespace: String,

        /// The memory ID to update
        id: String,

        /// The new metadata as a JSON object string
        metadata: String,
    },

    /// Normalize declared edge targets to qualified ids where they resolve
    ///
    /// For every non-ingested memory in the namespace, rewrites each target in
    /// `related_to`, `contained_by`, `governs`, `extracted_from` and
    /// `depends_on` to the qualified id it resolves to (when resolution is
    /// unambiguous). Uses the existing vector, so no re-embedding. Ingested
    /// nodes and code-node ids are never touched. Run with the daemon stopped.
    #[command(name = "normalize-metadata")]
    NormalizeMetadata {
        /// The exact project name
        namespace: String,
    },

    /// Task subsystem: the gate behind the pre-push hook (section 5)
    Task {
        #[command(subcommand)]
        action: TaskCommands,
    },

    /// Install NeuroStrata as a managed service on this system.
    /// Cross-platform: Linux uses systemd (user-level), macOS uses launchd,
    /// Windows uses NSSM/SCM. Installs the daemon + the backup timer.
    /// Idempotent — safe to re-run.
    Setup {
        /// Path to the NeuroStrata project root (where scripts/backup.sh lives).
        /// Defaults to current directory.
        #[arg(long)]
        repo_path: Option<std::path::PathBuf>,
    },

    /// Manage stable source IDs and their local NeuroStrata marker directories
    #[command(name = "project-context")]
    ProjectContext {
        #[command(subcommand)]
        action: ProjectContextCommands,
    },

    /// Git hook management: installs the one hook that exists
    Hooks {
        #[command(subcommand)]
        action: HooksCommands,
    },

    /// Project namespace lookups (no daemon, no database)
    Namespace {
        #[command(subcommand)]
        action: NamespaceCommands,
    },

    /// The project root marker (.NeuroStrata/config.json): show which one applies
    Root {
        #[command(subcommand)]
        action: RootCommands,
    },

    /// Share what your agents learn with the team's agents (SynapticMesh)
    ///
    /// The mesh is a standalone git repo the daemon owns; the project keeps
    /// only a pointer. Nothing here touches the LadybugDB, so the command
    /// runs without a daemon and without the store lock. `mesh` is the
    /// documented short alias.
    #[command(name = "synaptic-mesh", alias = "mesh")]
    SynapticMesh {
        #[command(subcommand)]
        action: crate::synaptic_mesh::SynapticMeshCommands,
    },

    /// Knowledge-graph embeddings: train TransE structural channel over
    /// GOVERNS/CONTAINS/RELATES_TO/DEPENDS_ON/EXTRACTED_FROM 5 edge types.
    /// Embeddings feed a capped secondary term into retrieval (≤15%) and power
    /// review-only duplicate-candidate ranking (`neurostrata_find_duplicate_candidates`).
    #[command(name = "kge")]
    Kge {
        #[command(subcommand)]
        action: KgeCommands,
    },

    /// Storage hygiene, snapshot checksums, and WAL status
    #[command(name = "storage")]
    Storage {
        #[command(subcommand)]
        action: StorageCommands,
    },

    /// Local-first RAG chat over project memories
    #[command(name = "chat")]
    Chat {
        #[command(subcommand)]
        action: ChatCommands,
    },

    /// Time-series and episodic metrics query/list
    #[command(name = "metrics")]
    Metrics {
        #[command(subcommand)]
        action: MetricsCommands,
    },

    /// Local deduplication learning loop: status/pause/resume/rollback/reset/train
    #[command(name = "learn")]
    Learn {
        #[command(subcommand)]
        action: LearnCommands,
    },

    /// Curated read-only GraphQL query execution
    #[command(name = "graphql")]
    Graphql {
        /// GraphQL query document
        #[arg(short, long)]
        query: String,
        /// Target namespace
        #[arg(short, long, default_value = "NeuroStrata")]
        namespace: String,
    },

    /// Define, validate, apply, revert, or inspect kinetic Action Types
    #[command(name = "action")]
    Action {
        #[command(subcommand)]
        action: ActionCommands,
    },

    /// Create, stage, evaluate SPARQL, diff, commit, drop, or list counterfactual Ontology Scenarios
    #[command(name = "scenario")]
    Scenario {
        #[command(subcommand)]
        scenario: ScenarioCommands,
    },

    /// Hydrate a 360-degree Ontology Object View for a memory, symbol, file, task, or digital twin
    #[command(name = "object-view")]
    ObjectView {
        /// Target namespace
        namespace: String,
        /// Memory ID or digital twin_id to inspect
        id: String,
        /// Optional counterfactual scenario ID
        #[arg(long)]
        scenario_id: Option<String>,
        /// Max recent action receipts to include in lineage (default 5, max 25)
        #[arg(long, default_value_t = 5)]
        include_history_limit: usize,
        /// Evaluate ActionType preconditions (default true)
        #[arg(long, default_value_t = true)]
        evaluate_action_preconditions: bool,
        /// Maximum serialized response bytes before truncation (default 8192)
        #[arg(long, default_value_t = 8192)]
        max_bytes: usize,
        /// Optional requested principal
        #[arg(long)]
        principal: Option<String>,
    },

    /// Single-call compound Code Finder, Blast-Radius & Governance Locator
    Locate {
        /// Target namespace
        namespace: String,
        /// Symbol name, file path, or natural-language localization query
        query: String,
        /// Optional directory or file path prefix filter
        #[arg(long)]
        path_prefix: Option<String>,
        /// Only return spans anchored to a specific AST symbol
        #[arg(long, default_value_t = false)]
        symbols_only: bool,
        /// Maximum ranked locations to return (default 8, max 20)
        #[arg(long, default_value_t = 8)]
        max_locations: usize,
        /// Maximum serialized response byte budget (default 6144)
        #[arg(long, default_value_t = 6144)]
        max_bytes: usize,
        /// Optional project root directory
        #[arg(long)]
        project_root: Option<String>,
        /// Optional requested principal
        #[arg(long)]
        principal: Option<String>,
    },

    /// Generate a 4-stop dependency-ordered Guided Diff Tour with blast-radius & GOVERNS audit
    #[command(name = "diff-tour")]
    DiffTour {
        /// Target namespace
        namespace: String,
        /// Optional path to a unified diff file (or '-' for stdin)
        #[arg(long)]
        diff_file: Option<String>,
        /// Inline unified diff text
        #[arg(long)]
        diff_text: Option<String>,
        /// Optional project root directory
        #[arg(long)]
        project_root: Option<String>,
        /// Maximum unchanged callers to list per item (default 15)
        #[arg(long, default_value_t = 15)]
        max_blast_radius_callers: usize,
        /// Optional requested principal
        #[arg(long)]
        principal: Option<String>,
    },

    /// Evaluate and manage longitudinal Architectural & Governance Code Insights
    #[command(name = "insights")]
    Insights {
        /// Target namespace
        namespace: String,
        /// Action: snapshot | series | define | remove
        #[arg(default_value = "snapshot")]
        action: String,
        /// Insight slug (optional filter on snapshot/series; required on define/remove)
        #[arg(long)]
        name: Option<String>,
        /// Human-readable title when defining a custom insight
        #[arg(long)]
        title: Option<String>,
        /// Custom insight query kind (sparql | lexical | ast_calls)
        #[arg(long)]
        query_kind: Option<String>,
        /// Custom insight query string
        #[arg(long)]
        query: Option<String>,
        /// Optional file/directory path prefix filter
        #[arg(long)]
        path_prefix: Option<String>,
        /// Optional start unix timestamp (seconds)
        #[arg(long)]
        from_ts: Option<i64>,
        /// Optional end unix timestamp (seconds)
        #[arg(long)]
        to_ts: Option<i64>,
        /// Optional number of bitemporal as_of backfill steps across [from_ts, to_ts]
        #[arg(long)]
        backfill_points: Option<usize>,
        /// Optional requested principal
        #[arg(long)]
        principal: Option<String>,
    },

    /// Manage and query Subject-Matter Domain Expertise, SKOS Concept Taxonomy & SME Frontier Advisor
    #[command(name = "taxonomy")]
    Taxonomy {
        #[command(subcommand)]
        taxonomy: TaxonomyCommands,
    },

    /// Inspect, verify or reconcile the persistent ontology catalog
    #[command(name = "ontology-catalog")]
    OntologyCatalog {
        #[command(subcommand)]
        catalog: OntologyCatalogCommands,
    },

    /// Validate the 3-tier Documentation Manifest and surface-diff gate
    #[command(name = "doc-gate")]
    DocGate {
        /// Optional project root directory (defaults to git root or current directory)
        #[arg(long)]
        root: Option<std::path::PathBuf>,
        /// Output JSON report
        #[arg(long)]
        json: bool,
    },

    /// Inspect and drive the pluggable workflow lifecycle state machine and connector
    #[command(name = "workflow")]
    Workflow {
        #[command(subcommand)]
        action: WorkflowCommands,
    },
    /// Interact with external data pools via registered DataConnectors
    #[command(name = "data-connector")]
    DataConnector {
        #[command(subcommand)]
        action: DataConnectorCommands,
    },

    /// Vault-LD sync: export/import vault notes + Canvas topology
    #[command(name = "vault-sync")]
    VaultSync {
        /// Sync direction: export (memories -> vault) or import (vault -> memories)
        action: String,
        /// The exact project name
        namespace: String,
        /// Directory of the Markdown vault
        vault_path: String,
        /// Directory for generated artifacts (export only)
        output_dir: String,
        /// Optional ReBAC principal
        principal: Option<String>,
    },
}

#[derive(Subcommand, Debug, Clone, PartialEq)]
enum WorkflowCommands {
    /// Show active workflow connector, captured scope, state digest, and changed paths
    #[command(alias = "connector")]
    Status {
        #[arg(long)]
        root: Option<std::path::PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// Print the formal workflow stage transition table
    Transitions {
        #[arg(long)]
        json: bool,
    },
    /// Install or verify lifecycle triggers for the active workflow connector
    #[command(alias = "install-triggers")]
    Install {
        #[arg(long)]
        root: Option<std::path::PathBuf>,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug, Clone, PartialEq)]
enum DataConnectorCommands {
    /// List all registered data connectors.
    List,
    /// Describe a registered pool on a connector.
    #[command(name = "describe")]
    Describe {
        /// Connector ID (from `list`)
        #[arg(long)]
        connector_id: String,
        /// Pool ID to describe
        #[arg(long)]
        pool_id: String,
        /// Optional requested principal
        #[arg(long)]
        principal: Option<String>,
    },
    /// Register a data pointer under the kernel's ReBAC + pre-gate enforcement.
    #[command(name = "register-pointer")]
    RegisterPointer {
        /// Target namespace
        namespace: String,
        /// Optional JSON payload string or @file path
        #[arg(long)]
        payload: Option<String>,
        /// Connector ID
        #[arg(long)]
        connector_id: Option<String>,
        /// Pointer ID
        #[arg(long)]
        pointer_id: Option<String>,
        /// Pool ID
        #[arg(long)]
        pool_id: Option<String>,
        /// Pointer URI
        #[arg(long)]
        pointer_uri: Option<String>,
        /// Entity type
        #[arg(long)]
        entity_type: Option<String>,
        /// Captured-at timestamp in epoch seconds
        #[arg(long)]
        captured_at_secs: Option<u64>,
        /// Maximum staleness in seconds
        #[arg(long)]
        max_staleness_secs: Option<u64>,
        /// Optional requested principal
        #[arg(long)]
        principal: Option<String>,
    },
    /// Resolve a bounded slice from a trusted pointer.
    #[command(name = "resolve")]
    Resolve {
        /// Target namespace
        namespace: String,
        /// Pointer ID
        #[arg(long)]
        pointer_id: String,
        /// Offset into the slice (default 0)
        #[arg(long, default_value_t = 0)]
        offset: u32,
        /// Maximum rows to resolve
        #[arg(long)]
        limit: u32,
        /// Maximum bytes to resolve
        #[arg(long)]
        max_bytes: u32,
        /// Optional captured-at timestamp (epoch seconds) for staleness override
        #[arg(long)]
        now_secs: Option<u64>,
        /// Optional requested principal
        #[arg(long)]
        principal: Option<String>,
    },
    /// Apply an external write-back guarded by receipt + CAS + pre/post gates.
    #[command(name = "apply-effect")]
    ApplyEffect {
        /// Target namespace
        namespace: String,
        /// Pointer ID
        #[arg(long)]
        pointer_id: String,
        /// Operation name (e.g. "append", "replace")
        #[arg(long)]
        operation: String,
        /// Optional JSON payload string or @file path
        #[arg(long)]
        payload: Option<String>,
        /// Action receipt ID
        #[arg(long)]
        action_receipt_id: String,
        /// Idempotency key
        #[arg(long)]
        idempotency_key: String,
        /// Expected source SHA-256
        #[arg(long)]
        expected_source_sha256: Option<String>,
        /// Optional captured-at timestamp (epoch seconds) for staleness override
        #[arg(long)]
        now_secs: Option<u64>,
        /// Optional requested principal
        #[arg(long)]
        principal: Option<String>,
    },
    /// Mediate a workflow transition + bounded data slice resolution.
    #[command(name = "mediate")]
    Mediate {
        /// Target namespace
        namespace: String,
        /// From workflow stage
        #[arg(long)]
        from_stage: String,
        /// To workflow stage
        #[arg(long)]
        to_stage: String,
        /// Whether the transition gate passed
        #[arg(long)]
        gate_passed: bool,
        /// Pointer ID
        #[arg(long)]
        pointer_id: String,
        /// Offset into the slice (default 0)
        #[arg(long, default_value_t = 0)]
        offset: u32,
        /// Maximum rows to resolve
        #[arg(long)]
        limit: u32,
        /// Maximum bytes to resolve
        #[arg(long)]
        max_bytes: u32,
        /// Optional captured-at timestamp (epoch seconds) for staleness override
        #[arg(long)]
        now_secs: Option<u64>,
        /// Optional requested principal
        #[arg(long)]
        principal: Option<String>,
    },
}

#[derive(Subcommand, Debug, Clone, PartialEq)]
enum LearnCommands {
    /// Show local deduplication learning status
    Status,
    /// Pause background candidate training
    Pause,
    /// Resume background candidate training
    Resume,
    /// Rollback active model to previous known-good version
    Rollback,
    /// Reset derived candidate datasets/models
    Reset {
        #[arg(long)]
        purge_observations: bool,
        #[arg(long)]
        confirm_purge: bool,
    },
    /// Build deduplication dataset and train/evaluate a candidate version
    Train {
        #[arg(long, default_value = "v1.0.0-local")]
        version: String,
    },
}

#[derive(Subcommand, Debug, Clone, PartialEq)]
enum ProjectContextCommands {
    /// Bind a stable source ID to an existing .NeuroStrata marker directory
    Bind {
        source_id: String,
        marker_path: std::path::PathBuf,
    },
    /// List configured source IDs and their marker directories
    List,
    /// Remove a source ID binding
    Unbind { source_id: String },
}

#[derive(Subcommand, Debug, Clone, PartialEq)]
pub(crate) enum TaskCommands {
    /// Run the gate: 0 clean, 1 violations, 2 could-not-check (section 5.1)
    ///
    /// Mirrors the Backup dispatch: ask a live daemon, else open the database
    /// for a metadata-only read, else report the infrastructure failure.
    Gate {
        /// The exact project name, e.g. 'NeuroStrata'
        namespace: String,

        /// With violations an unavailable database blocks the push too
        #[arg(long)]
        strict: bool,

        /// Run the engine against an in-memory fixture of planted violations
        /// (Q4.3 of docs/design-wiring-panel.md) and assert the produced
        /// violation-kind set matches the canonical three. Metadata-only,
        /// bypasses the daemon and the lock; `namespace` is ignored.
        #[arg(long)]
        self_test: bool,

        /// Gate this commit instead of the checkout: the doc gate takes the
        /// changed paths and added lines only from the committed range ending
        /// at it, and runs its file checks on that commit's own docs/ folder.
        /// The pre-push hook passes each pushed ref's commit (#1076).
        #[arg(long)]
        rev: Option<String>,

        /// The local ref being pushed (`refs/heads/<branch>`): its branch
        /// scopes the in-progress claim check and names the upstream.
        #[arg(long = "ref", requires = "rev")]
        git_ref: Option<String>,
    },

    /// The gate as an advisory report: violations, staleness, counts. Always exits 0
    Validate {
        /// The exact project name
        namespace: String,
    },

    /// One-shot, idempotent beads import: .beads/issues.jsonl -> tasks (section 7)
    Import {
        /// The exact project name
        namespace: String,

        /// Path to the exported JSONL (bd export .beads/beads.jsonl)
        #[arg(long)]
        from_beads: String,
    },
}

#[derive(Subcommand, Debug, Clone, PartialEq)]
pub(crate) enum NamespaceCommands {
    /// Print the namespace configured for a project: the project marker
    /// (.NeuroStrata/config.json), else the harness settings the installer
    /// wrote (Claude's .NeuroStrata/plugins/claude/neurostrata.json, else
    /// .claude/settings.local.json; then the opencode, codex, hermes,
    /// openclaw or GitHub CLI plugin config) in the checkout or its main
    /// checkout, else NEUROSTRATA_NAMESPACE, else the namespace in
    /// .NeuroStrata/session_queries.json, else the main checkout's folder
    /// name. Harness configs that disagree are reported on stderr unless the
    /// marker decides; the first in that order wins. Exits non-zero, naming
    /// the cause, when the directory does not exist, the marker or a harness
    /// config cannot be read, or no usable namespace is found. The git hooks
    /// call this.
    Resolve {
        /// Directory inside the project (default: the current directory)
        dir: Option<std::path::PathBuf>,
        /// Read the pre-push hook's stdin (`<local ref> <local sha> <remote
        /// ref> <remote sha>` lines) and print, one per line, every namespace
        /// the push must pass the task gate for: the checkout's folder name,
        /// the resolved namespace, and the namespace of each path the pushed
        /// commits change, and the namespace a marker the push deletes or
        /// changes named at the remote tip. Exits 1 on an unreadable marker
        /// on a pushed path, on a stdin line it cannot read, or when a
        /// committed and an untracked marker disagree.
        #[arg(long)]
        pushed: bool,
    },
}

#[derive(Subcommand, Debug, Clone, PartialEq)]
pub(crate) enum RootCommands {
    /// Show the root marker that applies to a folder and how it was found,
    /// its namespace and source_id, whether git tracks it, the cached root
    /// and whether it still exists, other markers below the folder, and
    /// project-context bindings that point at missing folders. Read-only:
    /// never starts a daemon and never writes.
    Show {
        /// Folder or file inside the project (default: the current directory)
        dir: Option<std::path::PathBuf>,
    },
    /// List the namespace's active memories whose stored paths are absolute
    /// inside the root (each with the exact neurostrata_supersede_memory call
    /// that makes them project-relative) and the paths that need a decision.
    /// Read-only: never starts a daemon and never writes. Exits 0 when nothing
    /// is fixable, else 1.
    Audit {
        /// Folder or file inside the project (default: the current directory)
        dir: Option<std::path::PathBuf>,
        /// Namespace to audit (default: the marker's namespace)
        #[arg(long)]
        namespace: Option<String>,
        /// A planned new root: print the corrections relative to it, so that
        /// applying them and then running `root set <path>` loses nothing
        #[arg(long = "for-root")]
        for_root: Option<std::path::PathBuf>,
        /// Print the report as JSON
        #[arg(long)]
        json: bool,
    },
    /// Make a folder the namespace's project root: write
    /// <dir>/.NeuroStrata/config.json (in the main checkout when <dir> is in
    /// a linked worktree) and set the cached root. Refuses a root change that
    /// would stop memories matching unless --force; see `root audit`.
    Set {
        /// The folder that becomes the root
        dir: std::path::PathBuf,
        /// The namespace the folder belongs to
        #[arg(long)]
        namespace: String,
        /// Record this project-context source id in the marker, and bind it
        /// when it is unbound or bound to a folder that no longer exists
        #[arg(long)]
        source_id: Option<String>,
        /// Replace another namespace's marker in <dir>, or move this
        /// namespace's marker from another folder of the checkout
        #[arg(long)]
        replace: bool,
        /// Change the root even when memories would stop matching
        #[arg(long)]
        force: bool,
    },
}

#[derive(Subcommand, Debug, Clone, PartialEq)]
pub(crate) enum HooksCommands {
    /// Write the pre-push hook into the directory git runs hooks from
    /// (core.hooksPath honored): the only hook the task system keeps. Also
    /// writes .NeuroStrata/config.json at the checkout top when the namespace
    /// is known, or says which root or namespace to choose.
    Install {
        /// Replace a pre-push hook NeuroStrata did not write
        #[arg(long)]
        force: bool,
        /// The namespace to record in .NeuroStrata/config.json (default: the
        /// one the harness configs, NEUROSTRATA_NAMESPACE or the ledger agree
        /// on; never the folder name)
        #[arg(long)]
        namespace: Option<String>,
    },

    /// Write the pre-commit hook (core.hooksPath honored): warns on a staged file
    /// with no recorded lookup in session_queries.json; runs check-staged-quality.sh
    /// first when present (nonzero exit blocks the commit). Optional; git repos only.
    InstallPreCommit,
}

#[derive(Subcommand, Debug, Clone, PartialEq)]
pub(crate) enum KgeCommands {
    /// Offline batch training of TransE structural embeddings over
    /// 5 typed graph edges (GOVERNS/CONTAINS/RELATES_TO/DEPENDS_ON/EXTRACTED_FROM).
    /// Writes artifact to `<db_path_parent>/kge/<scope>/` (model.bin + meta.json).
    Train {
        /// Train on a single namespace's subgraph (`kge/<ns>/`)
        #[arg(long)]
        namespace: Option<String>,
        /// Train on union of all namespaces' subgraphs (`kge/global/`)
        #[arg(long)]
        all: bool,
        /// SGD epochs (default: 50)
        #[arg(long, default_value_t = 50)]
        epochs: u32,
        /// Embedding dimension d (default: 64)
        #[arg(long, default_value_t = 64)]
        dim: u32,
        /// Structural weight capped [0, 0.3] (default: 0.15)
        #[arg(long, default_value_t = 0.15f32)]
        kge_weight: f32,
    },
}

#[derive(Subcommand, Debug, Clone, PartialEq)]
pub(crate) enum StorageCommands {
    /// Report store size, WAL size, and snapshot hygiene status
    Status,
    /// Verify SHA-256 checksums of an exported snapshot directory
    VerifySnapshot {
        #[arg(short, long)]
        dir: String,
    },
}

#[derive(Subcommand, Debug, Clone, PartialEq)]
pub(crate) enum ChatCommands {
    /// Ask a question over project memories using local-first RAG
    Ask {
        #[arg(short, long)]
        namespace: String,
        #[arg(short, long)]
        question: String,
        #[arg(long, default_value_t = 5)]
        top_k: usize,
    },
}

#[derive(Subcommand, Debug, Clone, PartialEq)]
pub(crate) enum MetricsCommands {
    /// List active time-series metric series
    List {
        #[arg(short, long)]
        namespace: Option<String>,
    },
    /// Query time-series samples for a metric
    Query {
        #[arg(short, long)]
        namespace: String,
        #[arg(short, long)]
        kind: String,
        #[arg(long)]
        name: String,
        #[arg(long, default_value_t = 100)]
        limit: usize,
    },
}

#[derive(Subcommand, Debug, Clone, PartialEq)]
pub(crate) enum ActionCommands {
    /// Define a new kinetic ActionType in a namespace
    Define {
        /// Target namespace
        namespace: String,
        /// ActionTypeDefinition JSON object string
        definition: String,
        /// Optional requested principal
        #[arg(long)]
        principal: Option<String>,
    },
    /// Dry-run validate an ActionType invocation without writing
    Validate {
        /// Target namespace
        namespace: String,
        /// ActionType slug
        slug: String,
        /// JSON object of parameters
        #[arg(long, default_value = "{}")]
        params: String,
        /// Optional requested principal
        #[arg(long)]
        principal: Option<String>,
        /// The caller's session: a task with a live claim changes status
        /// only for the session holding it, as with `neurostrata_task_update`;
        /// a note on the same status is open to every session
        #[arg(long)]
        session_id: Option<String>,
    },
    /// Execute a kinetic ActionType atomically and record a private receipt
    Apply {
        /// Target namespace
        namespace: String,
        /// ActionType slug
        slug: String,
        /// JSON object of parameters
        #[arg(long, default_value = "{}")]
        params: String,
        /// Optional requested principal
        #[arg(long)]
        principal: Option<String>,
        /// The caller's session: a task with a live claim changes status
        /// only for the session holding it, as with `neurostrata_task_update`;
        /// a note on the same status is open to every session
        #[arg(long)]
        session_id: Option<String>,
    },
    /// Revert a previously applied action receipt
    Revert {
        /// Target namespace
        namespace: String,
        /// Receipt ID to revert
        receipt_id: String,
        /// Force revert across newer target versions (requires owner/admin)
        #[arg(long, default_value_t = false)]
        force: bool,
        /// Optional requested principal
        #[arg(long)]
        principal: Option<String>,
        /// The caller's session. Kept for compatibility: an undo never
        /// changes a task, so it does not change what is undone
        #[arg(long)]
        session_id: Option<String>,
    },
    /// List redacted active action receipts in a namespace
    Log {
        /// Target namespace
        namespace: String,
        /// Maximum entries to return (default 100, max 1000)
        #[arg(long, default_value_t = 100)]
        limit: usize,
        /// Optional requested principal
        #[arg(long)]
        principal: Option<String>,
    },
}

fn action_command_to_json(action: &ActionCommands) -> anyhow::Result<serde_json::Value> {
    match action {
        ActionCommands::Define {
            namespace,
            definition,
            principal,
        } => {
            let def_val: serde_json::Value = serde_json::from_str(definition)
                .map_err(|e| anyhow::anyhow!("Invalid ActionTypeDefinition JSON: {e}"))?;
            let mut body = serde_json::json!({
                "namespace": namespace,
                "action": "define",
                "definition": def_val,
            });
            if let Some(p) = principal {
                body["principal"] = serde_json::json!(p);
            }
            Ok(body)
        }
        ActionCommands::Validate {
            namespace,
            slug,
            params,
            principal,
            session_id,
        } => {
            let params_val: serde_json::Value = serde_json::from_str(params)
                .map_err(|e| anyhow::anyhow!("Invalid params JSON: {e}"))?;
            let mut body = serde_json::json!({
                "namespace": namespace,
                "action": "validate",
                "session_id": session_id,
                "slug": slug,
                "params": params_val,
            });
            if let Some(p) = principal {
                body["principal"] = serde_json::json!(p);
            }
            Ok(body)
        }
        ActionCommands::Apply {
            namespace,
            slug,
            params,
            principal,
            session_id,
        } => {
            let params_val: serde_json::Value = serde_json::from_str(params)
                .map_err(|e| anyhow::anyhow!("Invalid params JSON: {e}"))?;
            let mut body = serde_json::json!({
                "namespace": namespace,
                "action": "apply",
                "session_id": session_id,
                "slug": slug,
                "params": params_val,
            });
            if let Some(p) = principal {
                body["principal"] = serde_json::json!(p);
            }
            Ok(body)
        }
        ActionCommands::Revert {
            namespace,
            receipt_id,
            force,
            principal,
            session_id,
        } => {
            let mut body = serde_json::json!({
                "namespace": namespace,
                "action": "revert",
                "session_id": session_id,
                "receipt_id": receipt_id,
                "force": force,
            });
            if let Some(p) = principal {
                body["principal"] = serde_json::json!(p);
            }
            Ok(body)
        }
        ActionCommands::Log {
            namespace,
            limit,
            principal,
        } => {
            let mut body = serde_json::json!({
                "namespace": namespace,
                "action": "log",
                "limit": limit,
            });
            if let Some(p) = principal {
                body["principal"] = serde_json::json!(p);
            }
            Ok(body)
        }
    }
}

#[derive(Subcommand, Debug, Clone, PartialEq)]
enum ScenarioCommands {
    /// Create a new counterfactual scenario overlay in a namespace
    Create {
        /// Target namespace
        namespace: String,
        /// Optional explicit scenario ID
        #[arg(long)]
        scenario_id: Option<String>,
        /// Optional human-readable scenario title
        #[arg(long)]
        title: Option<String>,
        /// Optional TTL in seconds (default 1800, max 86400)
        #[arg(long)]
        ttl_secs: Option<i64>,
        /// Optional requested principal
        #[arg(long)]
        principal: Option<String>,
    },
    /// Stage a memory upsert/retirement inside a scenario overlay
    #[command(name = "stage-memory")]
    StageMemory {
        /// Target namespace
        namespace: String,
        /// Scenario ID
        scenario_id: String,
        /// Memory content
        content: String,
        /// Optional explicit memory ID
        #[arg(long)]
        memory_id: Option<String>,
        /// Memory type (default "fact")
        #[arg(long, default_value = "fact")]
        memory_type: String,
        /// Optional metadata JSON object
        #[arg(long, default_value = "{}")]
        metadata: String,
        /// Optional live/staged memory ID to retire/supersede
        #[arg(long)]
        retire_id: Option<String>,
        /// Optional requested principal
        #[arg(long)]
        principal: Option<String>,
    },
    /// Stage a digital twin state mutation inside a scenario overlay
    #[command(name = "stage-twin")]
    StageTwin {
        /// Target namespace
        namespace: String,
        /// Scenario ID
        scenario_id: String,
        /// Digital twin ID
        twin_id: String,
        /// Variables JSON object (map of variable name -> finite f64)
        #[arg(long)]
        variables: String,
        /// Merge variables into existing state (default true)
        #[arg(long, default_value_t = true)]
        merge: bool,
        /// Optional TwinSchema ID
        #[arg(long)]
        schema_id: Option<String>,
        /// Optional requested principal
        #[arg(long)]
        principal: Option<String>,
    },
    /// Dry-run apply a kinetic ActionType inside a scenario overlay
    #[command(name = "apply-action")]
    ApplyAction {
        /// Target namespace
        namespace: String,
        /// Scenario ID
        scenario_id: String,
        /// ActionType slug
        slug: String,
        /// Action parameters JSON object
        #[arg(long, default_value = "{}")]
        params: String,
        /// Optional requested principal
        #[arg(long)]
        principal: Option<String>,
        /// The caller's session. Kept for compatibility: a scenario never
        /// stages a task change, so it does not change what is staged
        #[arg(long)]
        session_id: Option<String>,
    },
    /// Evaluate a SPARQL query over the merged live + scenario RDF dataset
    #[command(name = "eval")]
    Eval {
        /// Target namespace
        namespace: String,
        /// Scenario ID
        scenario_id: String,
        /// SPARQL query string
        query: String,
        /// Result format (json|xml|csv|tsv)
        #[arg(long, default_value = "json")]
        format: String,
    },
    /// Compute diff of a scenario against live state or another scenario
    Diff {
        /// Target namespace
        namespace: String,
        /// Scenario ID
        scenario_id: String,
        /// Optional second scenario ID for side-by-side diff
        #[arg(long)]
        compare_to: Option<String>,
    },
    /// Atomically commit a scenario overlay to the live store with CAS + SHACL + ReBAC gates
    Commit {
        /// Target namespace
        namespace: String,
        /// Scenario ID
        scenario_id: String,
        /// Enforce SHACL validation on commit (default true)
        #[arg(long, default_value_t = true)]
        enforce_shacl: bool,
        /// Optional requested principal
        #[arg(long)]
        principal: Option<String>,
        /// The caller's session. Kept for compatibility: a commit never
        /// writes task rows, so it does not change what is committed
        #[arg(long)]
        session_id: Option<String>,
    },
    /// Drop a scenario overlay without touching the live store
    Drop {
        /// Target namespace
        namespace: String,
        /// Scenario ID
        scenario_id: String,
    },
    /// Zero-mutation ontology blast-radius & semantic closure diff (dry run)
    PlanOntologyDiff {
        /// Target namespace
        namespace: String,
        /// Optional overlay scenario ID (defaults to active namespace)
        #[arg(long)]
        scenario_id: Option<String>,
        /// Turtle/N-Quads additions staged in the ephemeral sandbox
        #[arg(long)]
        add_turtle: Option<String>,
        /// Canonical N-Triple/N-Quad patterns retracted in the sandbox
        #[arg(long)]
        retract_triples: Vec<String>,
        /// Replacement SHACL shapes Turtle validated against the post-image
        #[arg(long)]
        candidate_shacl_turtle: Option<String>,
        /// Optional requested principal
        #[arg(long)]
        principal: Option<String>,
    },
    /// List active scenario overlays in a namespace
    List {
        /// Target namespace
        namespace: String,
    },
}

fn scenario_command_to_json(scenario: &ScenarioCommands) -> anyhow::Result<serde_json::Value> {
    match scenario {
        ScenarioCommands::Create {
            namespace,
            scenario_id,
            title,
            ttl_secs,
            principal,
        } => {
            let mut body = serde_json::json!({
                "namespace": namespace,
                "action": "create",
            });
            if let Some(id) = scenario_id {
                body["scenario_id"] = serde_json::json!(id);
            }
            if let Some(t) = title {
                body["title"] = serde_json::json!(t);
            }
            if let Some(ttl) = ttl_secs {
                body["ttl_secs"] = serde_json::json!(ttl);
            }
            if let Some(p) = principal {
                body["principal"] = serde_json::json!(p);
            }
            Ok(body)
        }
        ScenarioCommands::StageMemory {
            namespace,
            scenario_id,
            content,
            memory_id,
            memory_type,
            metadata,
            retire_id,
            principal,
        } => {
            let meta_val: serde_json::Value = serde_json::from_str(metadata)
                .map_err(|e| anyhow::anyhow!("Invalid metadata JSON: {e}"))?;
            let mut body = serde_json::json!({
                "namespace": namespace,
                "action": "stage_memory",
                "scenario_id": scenario_id,
                "content": content,
                "memory_type": memory_type,
                "metadata": meta_val,
            });
            if let Some(id) = memory_id {
                body["memory_id"] = serde_json::json!(id);
            }
            if let Some(rid) = retire_id {
                body["retire_id"] = serde_json::json!(rid);
            }
            if let Some(p) = principal {
                body["principal"] = serde_json::json!(p);
            }
            Ok(body)
        }
        ScenarioCommands::StageTwin {
            namespace,
            scenario_id,
            twin_id,
            variables,
            merge,
            schema_id,
            principal,
        } => {
            let vars_val: serde_json::Value = serde_json::from_str(variables)
                .map_err(|e| anyhow::anyhow!("Invalid variables JSON: {e}"))?;
            let mut body = serde_json::json!({
                "namespace": namespace,
                "action": "stage_twin",
                "scenario_id": scenario_id,
                "twin_id": twin_id,
                "variables": vars_val,
                "merge": merge,
            });
            if let Some(sid) = schema_id {
                body["schema_id"] = serde_json::json!(sid);
            }
            if let Some(p) = principal {
                body["principal"] = serde_json::json!(p);
            }
            Ok(body)
        }
        ScenarioCommands::ApplyAction {
            namespace,
            scenario_id,
            slug,
            params,
            principal,
            session_id,
        } => {
            let params_val: serde_json::Value = serde_json::from_str(params)
                .map_err(|e| anyhow::anyhow!("Invalid params JSON: {e}"))?;
            let mut body = serde_json::json!({
                "namespace": namespace,
                "action": "apply_action",
                "session_id": session_id,
                "scenario_id": scenario_id,
                "slug": slug,
                "params": params_val,
            });
            if let Some(p) = principal {
                body["principal"] = serde_json::json!(p);
            }
            Ok(body)
        }
        ScenarioCommands::Eval {
            namespace,
            scenario_id,
            query,
            format,
        } => Ok(serde_json::json!({
            "namespace": namespace,
            "action": "evaluate_sparql",
            "scenario_id": scenario_id,
            "query": query,
            "format": format,
        })),
        ScenarioCommands::Diff {
            namespace,
            scenario_id,
            compare_to,
        } => {
            let mut body = serde_json::json!({
                "namespace": namespace,
                "action": "diff",
                "scenario_id": scenario_id,
            });
            if let Some(other) = compare_to {
                body["compare_to_scenario_id"] = serde_json::json!(other);
            }
            Ok(body)
        }
        ScenarioCommands::Commit {
            namespace,
            scenario_id,
            enforce_shacl,
            principal,
            session_id,
        } => {
            let mut body = serde_json::json!({
                "namespace": namespace,
                "action": "commit",
                "session_id": session_id,
                "scenario_id": scenario_id,
                "enforce_shacl_on_commit": enforce_shacl,
            });
            if let Some(p) = principal {
                body["principal"] = serde_json::json!(p);
            }
            Ok(body)
        }
        ScenarioCommands::Drop {
            namespace,
            scenario_id,
        } => Ok(serde_json::json!({
            "namespace": namespace,
            "action": "drop",
            "scenario_id": scenario_id,
        })),
        ScenarioCommands::PlanOntologyDiff {
            namespace,
            scenario_id,
            add_turtle,
            retract_triples,
            candidate_shacl_turtle,
            principal,
        } => {
            let mut body = serde_json::json!({
                "namespace": namespace,
                "action": "plan_ontology_diff",
                "retract_triples": retract_triples,
            });
            if let Some(id) = scenario_id {
                body["scenario_id"] = serde_json::json!(id);
            }
            if let Some(t) = add_turtle {
                body["add_turtle"] = serde_json::json!(t);
            }
            if let Some(sh) = candidate_shacl_turtle {
                body["candidate_shacl_turtle"] = serde_json::json!(sh);
            }
            if let Some(p) = principal {
                body["principal"] = serde_json::json!(p);
            }
            Ok(body)
        }
        ScenarioCommands::List { namespace } => Ok(serde_json::json!({
            "namespace": namespace,
            "action": "list",
        })),
    }
}

#[derive(Subcommand, Debug, Clone, PartialEq)]
enum TaxonomyCommands {
    /// Set or atomically supersede the singleton Project Thesis for a namespace
    #[command(name = "set-thesis")]
    SetThesis {
        /// Target namespace
        namespace: String,
        /// Optional JSON payload string or @file path
        #[arg(long)]
        payload: Option<String>,
        /// Primary domain slug
        #[arg(long)]
        primary_domain: Option<String>,
        /// Project mission statement
        #[arg(long)]
        mission: Option<String>,
        /// Strategic and architectural direction
        #[arg(long)]
        direction: Option<String>,
        /// Comma-separated core pillar slugs
        #[arg(long, value_delimiter = ',')]
        core_pillars: Vec<String>,
        /// Comma-separated adjacent domain slugs
        #[arg(long, value_delimiter = ',')]
        adjacent_domains: Vec<String>,
        /// Comma-separated evaluation axis slugs
        #[arg(long, value_delimiter = ',')]
        evaluation_axes: Vec<String>,
        /// Optional requested principal
        #[arg(long)]
        principal: Option<String>,
    },
    /// Upsert or atomically supersede a SKOS subject-matter concept
    #[command(name = "upsert-concept")]
    UpsertConcept {
        /// Target namespace
        namespace: String,
        /// Optional JSON payload string or @file path
        #[arg(long)]
        payload: Option<String>,
        /// Canonical kebab-case concept slug
        #[arg(long)]
        slug: Option<String>,
        /// Preferred SKOS label
        #[arg(long)]
        pref_label: Option<String>,
        /// Subject-matter definition
        #[arg(long)]
        definition: Option<String>,
        /// Domain/pillar slug
        #[arg(long)]
        domain: Option<String>,
        /// Comma-separated broader parent concept slugs
        #[arg(long, value_delimiter = ',')]
        broader: Vec<String>,
        /// Comma-separated related concept slugs
        #[arg(long, value_delimiter = ',')]
        related_concepts: Vec<String>,
        /// Comma-separated contrasting concept slugs
        #[arg(long, value_delimiter = ',')]
        contrasts_with: Vec<String>,
        /// Realization status (unknown|unimplemented|partial|implemented|external_only)
        #[arg(long)]
        realization_status: Option<String>,
        /// Optional requested principal
        #[arg(long)]
        principal: Option<String>,
    },
    /// Render the hierarchical SKOS taxonomy tree
    Tree {
        /// Target namespace
        namespace: String,
        /// Optional domain filter
        #[arg(long)]
        domain: Option<String>,
        /// Optional root concept slug
        #[arg(long)]
        root_slug: Option<String>,
        /// Optional requested principal
        #[arg(long)]
        principal: Option<String>,
    },
    /// Generate an Ontology-Augmented Subject-Matter Briefing
    Briefing {
        /// Target namespace
        namespace: String,
        /// Topic or natural-language query
        #[arg(long)]
        query: Option<String>,
        /// Optional domain filter
        #[arg(long)]
        domain: Option<String>,
        /// Multi-hop expansion radius (1..=4, default 2)
        #[arg(long, default_value_t = 2)]
        max_hops: usize,
        /// Max seed concepts (default 8)
        #[arg(long, default_value_t = 8)]
        limit: usize,
        /// Optional requested principal
        #[arg(long)]
        principal: Option<String>,
    },
    /// Generate a Multi-Perspective Comparative Matrix across 2 or more concepts
    Compare {
        /// Target namespace
        namespace: String,
        /// Comma-separated concept slugs to compare (2 or more)
        #[arg(long, value_delimiter = ',', required = true)]
        slugs: Vec<String>,
        /// Optional comma-separated evaluation axis slugs
        #[arg(long, value_delimiter = ',')]
        axes: Vec<String>,
        /// Optional requested principal
        #[arg(long)]
        principal: Option<String>,
    },
    /// Compute Epistemic Coverage & Ontology Anti-Pattern Gaps
    Gaps {
        /// Target namespace
        namespace: String,
        /// Optional requested principal
        #[arg(long)]
        principal: Option<String>,
    },
    /// Run SME Opportunity & Frontier Synthesis Advisor
    Advise {
        /// Target namespace
        namespace: String,
        /// Optional query or topic focus
        #[arg(long)]
        query: Option<String>,
        /// Optional domain filter
        #[arg(long)]
        domain: Option<String>,
        /// Max ranked recommendations to return (default 5, max 20)
        #[arg(long, default_value_t = 5)]
        top_k: usize,
        /// Optional requested principal
        #[arg(long)]
        principal: Option<String>,
    },
}

#[derive(Subcommand, Debug, Clone, PartialEq)]
enum OntologyCatalogCommands {
    /// Summarize the managed catalog for a namespace
    Status {
        /// Target namespace
        namespace: String,
        /// Include the managed graph entries
        #[arg(long)]
        include_graphs: bool,
        /// Page size for included graphs (default 100, max 1000)
        #[arg(long)]
        limit: Option<u32>,
        /// Optional requested principal
        #[arg(long)]
        principal: Option<String>,
    },
    /// Report drift between authoritative sources and the catalog
    Verify {
        /// Target namespace
        namespace: String,
        /// Restrict to one managed graph IRI
        #[arg(long)]
        graph_iri: Option<String>,
        /// Restrict to one authoritative source id
        #[arg(long)]
        source_id: Option<String>,
        /// Optional requested principal
        #[arg(long)]
        principal: Option<String>,
    },
    /// Reconcile or rebuild the catalog from authoritative sources
    Project {
        /// Target namespace
        namespace: String,
        /// reconcile (repair drift) or rebuild (drop then project)
        #[arg(long, default_value = "reconcile")]
        mode: String,
        /// all, embedded, registry or ontology_memory
        #[arg(long, default_value = "all")]
        source: String,
        /// Optional requested principal
        #[arg(long)]
        principal: Option<String>,
    },
    /// List managed graph IRIs for a namespace
    Graphs {
        /// Target namespace
        namespace: String,
        /// Literal stored graph-IRI prefix filter
        #[arg(long)]
        prefix: Option<String>,
        /// Page size (default 100, max 1000)
        #[arg(long)]
        limit: Option<u32>,
        /// Optional requested principal
        #[arg(long)]
        principal: Option<String>,
    },
}

fn ontology_catalog_command_to_json(catalog: &OntologyCatalogCommands) -> serde_json::Value {
    match catalog {
        OntologyCatalogCommands::Status {
            namespace,
            include_graphs,
            limit,
            principal,
        } => {
            let mut body = serde_json::json!({
                "namespace": namespace,
                "action": "status",
                "include_graphs": include_graphs,
            });
            if let Some(limit) = limit {
                body["limit"] = serde_json::json!(limit);
            }
            if let Some(principal) = principal {
                body["principal"] = serde_json::json!(principal);
            }
            body
        }
        OntologyCatalogCommands::Verify {
            namespace,
            graph_iri,
            source_id,
            principal,
        } => {
            let mut body = serde_json::json!({
                "namespace": namespace,
                "action": "verify",
            });
            if let Some(graph_iri) = graph_iri {
                body["graph_iri"] = serde_json::json!(graph_iri);
            }
            if let Some(source_id) = source_id {
                body["source_id"] = serde_json::json!(source_id);
            }
            if let Some(principal) = principal {
                body["principal"] = serde_json::json!(principal);
            }
            body
        }
        OntologyCatalogCommands::Project {
            namespace,
            mode,
            source,
            principal,
        } => {
            let mut body = serde_json::json!({
                "namespace": namespace,
                "action": "project",
                "mode": mode,
                "source": source,
            });
            if let Some(principal) = principal {
                body["principal"] = serde_json::json!(principal);
            }
            body
        }
        OntologyCatalogCommands::Graphs {
            namespace,
            prefix,
            limit,
            principal,
        } => {
            let mut body = serde_json::json!({
                "namespace": namespace,
                "action": "graphs",
            });
            if let Some(prefix) = prefix {
                body["prefix"] = serde_json::json!(prefix);
            }
            if let Some(limit) = limit {
                body["limit"] = serde_json::json!(limit);
            }
            if let Some(principal) = principal {
                body["principal"] = serde_json::json!(principal);
            }
            body
        }
    }
}

fn parse_inline_or_file_json(raw: &str) -> anyhow::Result<serde_json::Value> {
    let trimmed = raw.trim();
    let content = if let Some(path) = trimmed.strip_prefix('@') {
        std::fs::read_to_string(path)
            .map_err(|e| anyhow::anyhow!("failed to read JSON file '{path}': {e}"))?
    } else {
        trimmed.to_string()
    };
    serde_json::from_str(&content).map_err(|e| anyhow::anyhow!("invalid JSON payload: {e}"))
}

fn taxonomy_command_to_json(taxonomy: &TaxonomyCommands) -> anyhow::Result<serde_json::Value> {
    match taxonomy {
        TaxonomyCommands::SetThesis {
            namespace,
            payload,
            primary_domain,
            mission,
            direction,
            core_pillars,
            adjacent_domains,
            evaluation_axes,
            principal,
        } => {
            let mut body = if let Some(raw) = payload {
                parse_inline_or_file_json(raw)?
            } else {
                serde_json::json!({})
            };
            body["namespace"] = serde_json::json!(namespace);
            body["operation"] = serde_json::json!("set_thesis");
            if let Some(v) = primary_domain {
                body["primary_domain"] = serde_json::json!(v);
            }
            if let Some(v) = mission {
                body["mission"] = serde_json::json!(v);
            }
            if let Some(v) = direction {
                body["direction"] = serde_json::json!(v);
            }
            if !core_pillars.is_empty() {
                body["core_pillars"] = serde_json::json!(core_pillars);
            }
            if !adjacent_domains.is_empty() {
                body["adjacent_domains"] = serde_json::json!(adjacent_domains);
            }
            if !evaluation_axes.is_empty() {
                body["evaluation_axes"] = serde_json::json!(evaluation_axes);
            }
            if let Some(p) = principal {
                body["principal"] = serde_json::json!(p);
            }
            Ok(body)
        }
        TaxonomyCommands::UpsertConcept {
            namespace,
            payload,
            slug,
            pref_label,
            definition,
            domain,
            broader,
            related_concepts,
            contrasts_with,
            realization_status,
            principal,
        } => {
            let mut body = if let Some(raw) = payload {
                parse_inline_or_file_json(raw)?
            } else {
                serde_json::json!({})
            };
            body["namespace"] = serde_json::json!(namespace);
            body["operation"] = serde_json::json!("upsert_concept");
            if let Some(v) = slug {
                body["slug"] = serde_json::json!(v);
            }
            if let Some(v) = pref_label {
                body["pref_label"] = serde_json::json!(v);
            }
            if let Some(v) = definition {
                body["definition"] = serde_json::json!(v);
            }
            if let Some(v) = domain {
                body["domain"] = serde_json::json!(v);
            }
            if !broader.is_empty() {
                body["broader"] = serde_json::json!(broader);
            }
            if !related_concepts.is_empty() {
                body["related_concepts"] = serde_json::json!(related_concepts);
            }
            if !contrasts_with.is_empty() {
                body["contrasts_with"] = serde_json::json!(contrasts_with);
            }
            if let Some(v) = realization_status {
                body["realization_status"] = serde_json::json!(v);
            }
            if let Some(p) = principal {
                body["principal"] = serde_json::json!(p);
            }
            Ok(body)
        }
        TaxonomyCommands::Tree {
            namespace,
            domain,
            root_slug,
            principal,
        } => {
            let mut body = serde_json::json!({
                "namespace": namespace,
                "operation": "tree",
            });
            if let Some(d) = domain {
                body["domain"] = serde_json::json!(d);
            }
            if let Some(r) = root_slug {
                body["root_slug"] = serde_json::json!(r);
            }
            if let Some(p) = principal {
                body["principal"] = serde_json::json!(p);
            }
            Ok(body)
        }
        TaxonomyCommands::Briefing {
            namespace,
            query,
            domain,
            max_hops,
            limit,
            principal,
        } => {
            let mut body = serde_json::json!({
                "namespace": namespace,
                "operation": "briefing",
                "max_hops": max_hops,
                "limit": limit,
            });
            if let Some(q) = query {
                body["query"] = serde_json::json!(q);
            }
            if let Some(d) = domain {
                body["domain"] = serde_json::json!(d);
            }
            if let Some(p) = principal {
                body["principal"] = serde_json::json!(p);
            }
            Ok(body)
        }
        TaxonomyCommands::Compare {
            namespace,
            slugs,
            axes,
            principal,
        } => {
            let mut body = serde_json::json!({
                "namespace": namespace,
                "operation": "compare",
                "slugs": slugs,
            });
            if !axes.is_empty() {
                body["axes"] = serde_json::json!(axes);
            }
            if let Some(p) = principal {
                body["principal"] = serde_json::json!(p);
            }
            Ok(body)
        }
        TaxonomyCommands::Gaps {
            namespace,
            principal,
        } => {
            let mut body = serde_json::json!({
                "namespace": namespace,
                "operation": "gaps",
            });
            if let Some(p) = principal {
                body["principal"] = serde_json::json!(p);
            }
            Ok(body)
        }
        TaxonomyCommands::Advise {
            namespace,
            query,
            domain,
            top_k,
            principal,
        } => {
            let mut body = serde_json::json!({
                "namespace": namespace,
                "operation": "advise",
                "top_k": top_k,
            });
            if let Some(q) = query {
                body["query"] = serde_json::json!(q);
            }
            if let Some(d) = domain {
                body["domain"] = serde_json::json!(d);
            }
            if let Some(p) = principal {
                body["principal"] = serde_json::json!(p);
            }
            Ok(body)
        }
    }
}

/// What a health probe actually found.
///
/// Silence is the case worth naming. A daemon busy inside the engine answers
/// nothing for minutes at a time, and reporting that as "no daemon is running"
/// sends people hunting a process that is very much alive -- or worse, killing
/// it and losing every write since the last checkpoint. Silence cannot be
/// resolved from here either: on this machine a connection to the port with
/// nothing behind it hangs instead of being refused, so a timeout genuinely
/// means "one of two things". Say that, rather than pick one.
#[derive(Clone, Copy, PartialEq, Debug)]
enum DaemonProbe {
    Responsive,
    Silent,
    Absent,
}

/// Kept separate from the request so the distinction can be tested without a
/// socket. Only an explicit refusal proves absence.
fn classify_probe(reached: bool, refused: bool) -> DaemonProbe {
    if reached {
        DaemonProbe::Responsive
    } else if refused {
        DaemonProbe::Absent
    } else {
        DaemonProbe::Silent
    }
}

/// Whether the answering daemon runs the build the binary on disk holds.
enum Skew {
    InSync(String),
    Stale(String),
}

/// Kept separate from the request so the verdict is testable without a
/// socket. A daemon that cannot answer /info predates build verification,
/// so it is strictly older than any binary that asks -- stale by definition.
fn skew_verdict(info: Option<&serde_json::Value>, own: (u64, u64)) -> Skew {
    let info = match info {
        Some(i) => i,
        None => return Skew::Stale(
            "the daemon predates build verification (no /info), so it is older than this binary"
                .to_string(),
        ),
    };
    let hash = info.get("exe_hash").and_then(|v| v.as_u64());
    let len = info.get("exe_len").and_then(|v| v.as_u64());
    let version = info
        .get("version")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown");
    if hash == Some(own.0) && len == Some(own.1) {
        Skew::InSync(version.to_string())
    } else {
        Skew::Stale(format!(
            "daemon runs a different build (exe hash {:016x}, this binary {:016x}, started at unix {})",
            hash.unwrap_or(0),
            own.0,
            info.get("started_at").and_then(|v| v.as_i64()).unwrap_or(0)
        ))
    }
}

/// The gate's identity check (Task 1, J9): before the gate trusts a
/// /tasks/gate answer, the answering process's build fingerprint must
/// match the build this binary expects. /health answering proves only
/// that *something* is listening on the fixed port -- a squatter
/// answers it too. So the gate fetches /info and compares the build
/// fingerprint before any gate request is made. On mismatch the
/// refusal names the expected and reported fingerprints, because
/// "an old daemon" and "another process on the port" need different
/// operator actions.
///
/// What the fingerprint proves, and what it does not: the comparison
/// proves build identity only -- the fingerprint is computable from
/// the readable binary; it is not a secret. The /info probe itself
/// carries the bearer (fetch_daemon_info sends it), so the probe MAY
/// expose the bearer to a squatter before the comparison runs. That
/// exposure is accepted because the bearer alone unlocks nothing
/// destructive (DR-5 leak containment).
/// INVARIANT: the operator token is never sent to a daemon whose
/// fingerprint has not been verified; the bearer is expendable by
/// design (DR-5 leak containment).
fn gate_verify_daemon(info: Option<&serde_json::Value>, own: (u64, u64)) -> Result<(), String> {
    match skew_verdict(info, own) {
        Skew::InSync(_) => Ok(()),
        Skew::Stale(detail) => Err(format!(
            "refusing to trust the daemon on {}: this binary's build \
             fingerprint is {:016x}/{}, and the answering process is a different \
             build ({}) -- it may be a stale daemon or another process squatting \
             on the port",
            resolved_daemon_addr().addr(),
            own.0,
            own.1,
            detail
        )),
    }
}

/// The identity probe is bounded independently of the 500 ms health probe:
/// a daemon that answers /health but stalls on /info must not hold `root show`
/// forever. On expiry this returns None, which the gate reads as stale and
/// `root show` reports as an unknown cached root.
const DAEMON_INFO_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

async fn fetch_daemon_info() -> Option<serde_json::Value> {
    fetch_daemon_info_from(&resolved_daemon_addr().url("/info")).await
}

async fn fetch_daemon_info_from(url: &str) -> Option<serde_json::Value> {
    let res = daemon_http_client()
        .get(url)
        .timeout(DAEMON_INFO_TIMEOUT)
        .send()
        .await
        .ok()?;
    if !res.status().is_success() {
        return None;
    }
    res.json::<serde_json::Value>().await.ok()
}

/// Read the configured db_path, or None if the config cannot be read.
/// Used by the proxy mode to locate the lock file before deciding whether
/// to spawn a competing daemon.
fn config_db_path() -> Option<String> {
    match Config::load() {
        // Config::load() is read-only: it never materializes a config file,
        // which a congested-proxy probe has no business doing.
        Ok(c) => Some(c.db_path.to_string_lossy().to_string()),
        Err(e) => {
            tracing::warn!("config_db_path failed to load config: {e}");
            None
        }
    }
}

/// Surface a pending first-run embedding-model choice, if materialization
/// recorded one. Called at interactive dispatch only — the caller has
/// already excluded the daemon and shutdown commands — and the seam
/// re-checks that stdin is a terminal before anything is presented. Runs
/// before the command executes, so a pick is persisted before any store
/// creation on its path. A failure is reported, never fatal to the
/// command.
fn surface_pending_model_choice() {
    use crate::model_choice::ChoiceResponse;
    use std::io::{IsTerminal, Write};
    let Some(db_path) = config_db_path() else {
        return;
    };
    let interactive = std::io::stdin().is_terminal();
    let mut responder = |offer: &str| -> ChoiceResponse {
        println!("{offer}");
        print!("Choose a model by number, or enter 0 to keep the current default: ");
        let _ = std::io::stdout().flush();
        let mut line = String::new();
        if std::io::stdin().read_line(&mut line).is_err() {
            return ChoiceResponse::Invalid;
        }
        // 0 is the documented decline input; a number picks that entry
        // (an out-of-range number is invalid, handled by the seam);
        // anything else — text, blank — is invalid, not a decline.
        match line.trim().parse::<usize>() {
            Ok(0) => ChoiceResponse::Decline,
            Ok(n) => ChoiceResponse::Pick(n - 1),
            Err(_) => ChoiceResponse::Invalid,
        }
    };
    match crate::model_choice::surface_pending_choice(
        &crate::embed::config_dir(),
        std::path::Path::new(&db_path),
        interactive,
        &mut responder,
    ) {
        Ok(crate::model_choice::PendingChoiceOutcome::Chosen(name)) => {
            println!("Embedding model set to {name} for this install.");
        }
        Ok(crate::model_choice::PendingChoiceOutcome::InvalidInput) => {
            println!(
                "That was not a valid choice, so nothing was changed. The embedding-model choice will be offered again at the next command."
            );
        }
        Ok(_) => {}
        Err(e) => eprintln!("Could not apply the pending embedding-model choice: {e}"),
    }
}

/// Where crash breadcrumbs go: a `crash` directory beside the database.
///
/// The database already lives under the user's own config directory, so the
/// breadcrumbs do too -- no privileged path, no setup, and nothing an
/// operator has to remove by hand. When the config cannot be read there is
/// no database path to follow, so the breadcrumbs go to the config
/// directory itself.
fn crash_dir() -> std::path::PathBuf {
    if let Ok(config) = Config::from_default_path()
        && let Some(parent) = config.db_path.parent()
    {
        return parent.join("crash");
    }
    crate::util::home_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join(".config")
        .join("neurostrata")
        .join("crash")
}

fn dispatch_project_context(
    action: &ProjectContextCommands,
    config_path: &std::path::Path,
) -> anyhow::Result<String> {
    // Held across the read and the save so `root set --source-id` cannot
    // check and write in between.
    let _lock = crate::config::ConfigLock::acquire(config_path)?;
    let mut config = Config::load_from(config_path)?;
    let (output, changed) = match action {
        ProjectContextCommands::Bind {
            source_id,
            marker_path,
        } => {
            config.bind_project_context(source_id, marker_path)?;
            let canonical = config
                .project_contexts
                .get(source_id)
                .expect("successful bind stores its source ID");
            (
                format!("Bound {source_id} to {}", canonical.display()),
                true,
            )
        }
        ProjectContextCommands::List => {
            let mut entries: Vec<_> = config.project_contexts.iter().collect();
            entries.sort_by_key(|(left, _)| *left);
            let output = if entries.is_empty() {
                "No project contexts configured.".to_string()
            } else {
                entries
                    .into_iter()
                    .map(|(source_id, path)| format!("{source_id}\t{}", path.display()))
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            (output, false)
        }
        ProjectContextCommands::Unbind { source_id } => {
            config.unbind_project_context(source_id)?;
            (format!("Unbound {source_id}"), true)
        }
    };

    if changed {
        config.save_to(config_path)?;
    }
    Ok(output)
}

async fn probe_daemon() -> DaemonProbe {
    match daemon_http_client()
        .get(resolved_daemon_addr().health_url())
        .timeout(std::time::Duration::from_millis(500))
        .send()
        .await
    {
        Ok(_) => classify_probe(true, false),
        Err(e) => classify_probe(false, e.is_connect()),
    }
}

/// The file a daemon holds an exclusive lock on for its whole life.
///
/// The port cannot say when a daemon is finished: axum closes its listener
/// before the final checkpoint runs, so a refused connection arrives while the
/// process still owns the database. The OS releases this lock only when the
/// process exits -- cleanly, killed or crashed -- so a held lock proves the
/// daemon is still there, and a free one proves it is gone.
fn daemon_lock_path(db_path: &std::path::Path) -> std::path::PathBuf {
    // Canonicalize the parent directory so equivalent spellings of the
    // same store (`a/../a/ladybug.store`, a symlinked directory, a `.`
    // component) derive one lock file: flock is per-file, so two
    // spellings of the lock path would be two different locks and a
    // daemon could open the store while a restore holds its lock. The
    // store file itself need not exist yet (a restore takes the lock
    // before installing it), so only the parent is canonicalized and
    // the file name is carried over verbatim. A parent that cannot be
    // canonicalized yet (it does not exist) falls back to the verbatim
    // spelling; `open_daemon_lock` creates that parent, and later
    // callers canonicalize it once it exists.
    if let Some(file_name) = db_path.file_name() {
        let mut lock_name = file_name.to_owned();
        lock_name.push(".daemon.lock");
        let parent = db_path.parent().unwrap_or_else(|| std::path::Path::new(""));
        let parent = if parent.as_os_str().is_empty() {
            std::path::Path::new(".")
        } else {
            parent
        };
        if let Ok(canonical_parent) = std::fs::canonicalize(parent) {
            return canonical_parent.join(std::path::PathBuf::from(lock_name));
        }
    }
    let mut path = db_path.as_os_str().to_owned();
    path.push(".daemon.lock");
    std::path::PathBuf::from(path)
}

fn open_daemon_lock(db_path: &std::path::Path) -> std::io::Result<std::fs::File> {
    let path = daemon_lock_path(db_path);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
}

/// Takes the daemon lock if nobody holds it. `Ok(None)` means someone does: a
/// daemon, or a CLI command working on the store. Every lock check and every
/// holder goes through here.
fn try_take_store_lock(db_path: &std::path::Path) -> std::io::Result<Option<std::fs::File>> {
    let file = open_daemon_lock(db_path).map_err(|e| {
        std::io::Error::new(
            e.kind(),
            format!(
                "could not open {}: {e}",
                daemon_lock_path(db_path).display()
            ),
        )
    })?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(e)) => Err(e),
    }
}

/// The lock for a CLI command that opens the store itself, held until the
/// guard drops, so no daemon can start while the command works. `None` when
/// it cannot be taken; the command must not open the store then.
fn hold_store_lock(db_path: &std::path::Path) -> Option<std::fs::File> {
    try_take_store_lock(db_path).unwrap_or_else(|e| {
        tracing::warn!(
            "the store lock for {} could not be taken: {e}",
            db_path.display()
        );
        None
    })
}

/// Held for the life of the daemon process and never dropped, so the lock goes
/// with the process rather than with anything that runs before the database
/// has closed.
static DAEMON_LOCK: std::sync::OnceLock<std::fs::File> = std::sync::OnceLock::new();

/// What a stopping daemon leaves in its exit report for `shutdown` to read.
const FINAL_CHECKPOINT_OK: &str = "checkpointed";

/// Where a stopping daemon reports how its final checkpoint went. It is not
/// the lock file: the next daemon rewrites that as soon as it takes the lock,
/// which could erase the report before `shutdown` has read it.
fn daemon_exit_report_path(db_path: &std::path::Path) -> std::path::PathBuf {
    let mut path = db_path.as_os_str().to_owned();
    path.push(".daemon.exit");
    std::path::PathBuf::from(path)
}

/// Where a starting daemon parks a checkpoint report left in the lock file by
/// a daemon built before the exit report had its own file. The lock file is
/// emptied on takeover; without this stash `shutdown` loses the report when a
/// replacement takes the lock before the old daemon's shutdown reads it.
fn daemon_legacy_report_path(db_path: &std::path::Path) -> std::path::PathBuf {
    let mut path = db_path.as_os_str().to_owned();
    path.push(".daemon.legacy-report");
    std::path::PathBuf::from(path)
}

/// Where a daemon writes its process id once it holds the lock. Not the lock
/// file itself: on Windows the lock is mandatory, so no other process can read
/// the lock file while a daemon holds it.
fn daemon_pid_path(db_path: &std::path::Path) -> std::path::PathBuf {
    let mut path = db_path.as_os_str().to_owned();
    path.push(".daemon.pid");
    std::path::PathBuf::from(path)
}

/// Who holds the daemon lock, as read from the pid file (see
/// `take_daemon_lock`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LockHolder {
    /// A current daemon, by process id.
    Pid(u32),
    /// No id: a daemon between taking the lock and writing its id, a daemon
    /// built before the pid file existed, or a file that could not be read.
    Starting,
    /// A daemon built before the pid file existed, or anything other than a
    /// process id in the pid file.
    Legacy,
}

impl LockHolder {
    fn read(db_path: &std::path::Path) -> Self {
        let text = std::fs::read_to_string(daemon_pid_path(db_path)).unwrap_or_default();
        let text = text.trim();
        if text.is_empty() {
            LockHolder::Starting
        } else if let Ok(pid) = text.parse() {
            LockHolder::Pid(pid)
        } else {
            LockHolder::Legacy
        }
    }

    /// Whether `now` is a different daemon than `self`. Only a different
    /// process id proves a new holder; a daemon that has not written its id
    /// yet is not one.
    fn replaced_by(self, now: LockHolder) -> bool {
        match (self, now) {
            (LockHolder::Pid(was), LockHolder::Pid(is)) => was != is,
            (LockHolder::Legacy, LockHolder::Pid(_)) => true,
            _ => false,
        }
    }
}

/// The exit report written by the daemon with process id `pid`, once it has
/// written one. The report file starts with the id of the daemon that wrote
/// it, so a report left by any other daemon is never taken for this one's.
fn exit_report_of(db_path: &std::path::Path, pid: u32) -> Option<String> {
    let text = std::fs::read_to_string(daemon_exit_report_path(db_path)).ok()?;
    let (id, report) = text.split_once('\n')?;
    (id.parse::<u32>().ok()? == pid).then(|| report.to_string())
}

/// The report of a daemon built before the exit report had its own file: it
/// wrote the report into the lock file. A current daemon empties the lock
/// file when it takes the lock and never writes a report there.
fn report_in_lock_file(db_path: &std::path::Path) -> Option<String> {
    legacy_report(std::fs::read_to_string(daemon_lock_path(db_path)).ok()?)
}

/// The same report, read through the handle that holds the lock. On Windows
/// the lock refuses reads through any other handle, so the daemon that just
/// took the lock must read the file through its own.
fn report_in_held_lock(file: &std::fs::File) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = file;
    let mut text = String::new();
    file.seek(SeekFrom::Start(0)).ok()?;
    file.read_to_string(&mut text).ok()?;
    legacy_report(text)
}

fn legacy_report(text: String) -> Option<String> {
    (text == FINAL_CHECKPOINT_OK || text.starts_with("error: ")).then_some(text)
}

/// Consume a parked legacy report, but only for the daemon that parked it.
/// The stash is one-shot so a later shutdown cannot mistake an old daemon's
/// report for the one it is stopping.
fn parked_legacy_report(db_path: &std::path::Path, current: LockHolder) -> Option<String> {
    let path = daemon_legacy_report_path(db_path);
    let text = std::fs::read_to_string(&path).ok()?;
    let (pid, report) = text.split_once('\n')?;
    let matches = match current {
        LockHolder::Pid(holder) => pid.parse::<u32>().ok() == Some(holder),
        LockHolder::Starting | LockHolder::Legacy => false,
    };
    if matches {
        let _ = std::fs::remove_file(&path);
        Some(report.to_string())
    } else {
        None
    }
}

/// The final checkpoint report of the daemon `shutdown` stopped (`holder`),
/// or empty when there is none. `current` is the lock holder now; `replaced`
/// says a different daemon took the lock after `holder` exited.
fn stopped_daemon_report(
    db_path: &std::path::Path,
    holder: LockHolder,
    current: LockHolder,
    replaced: bool,
) -> String {
    let own_report = match holder {
        LockHolder::Pid(pid) => exit_report_of(db_path, pid),
        _ => None,
    };
    own_report
        .or_else(|| {
            if replaced {
                None
            } else {
                report_in_lock_file(db_path)
            }
        })
        // A parked report belongs to the older daemon that `current` (the
        // parker) found, never to the parker itself. So skip it when the
        // stopped daemon is `current`: a parking daemon that crashed would be
        // credited with the old one's checkpoint. Comparing holders instead
        // of `replaced` also covers a replacement that took the lock just
        // after the wait loop saw it free.
        .or_else(|| {
            if current != holder {
                parked_legacy_report(db_path, current)
            } else {
                None
            }
        })
        .unwrap_or_default()
}

/// How long a starting daemon keeps retrying a lock that someone else holds.
/// `daemon_holds_lock` takes the lock for an instant when it finds it free, so
/// a daemon starting at that instant would otherwise refuse to run.
const DAEMON_LOCK_RETRY: std::time::Duration = std::time::Duration::from_secs(2);

/// Takes the daemon lock, or refuses: a second daemon would open the database
/// while the first one is writing to it.
fn take_daemon_lock(db_path: &std::path::Path) -> anyhow::Result<std::fs::File> {
    let deadline = std::time::Instant::now() + DAEMON_LOCK_RETRY;
    loop {
        match try_take_store_lock(db_path)? {
            Some(file) => {
                // A daemon built before the exit report file may have left
                // its checkpoint in the lock file. Park it before emptying
                // the file so `shutdown` can still report it after this
                // daemon takes over. Tagged with this daemon's id so only the
                // replacement this stash belongs to consumes it.
                if let Some(report) = report_in_held_lock(&file) {
                    let parked = format!("{}\n{}", std::process::id(), report);
                    // Emptying the lock file anyway is deliberate: a report
                    // left there could later be read as this daemon's own.
                    // Losing it only means `shutdown` cannot confirm the old
                    // daemon's checkpoint.
                    if let Err(e) = std::fs::write(daemon_legacy_report_path(db_path), parked) {
                        tracing::warn!(
                            "could not park the previous daemon's checkpoint report: {e}"
                        );
                    }
                }
                // The process id identifies this daemon: `shutdown` uses it
                // to tell this daemon from one that replaces it, and to pick
                // out this daemon's exit report.
                file.set_len(0)?;
                std::fs::write(daemon_pid_path(db_path), std::process::id().to_string())?;
                return Ok(file);
            }
            None if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            None => {
                return Err(anyhow::anyhow!(
                    "Another NeuroStrata daemon, or a CLI command working on the store, holds {:?}.",
                    db_path
                ));
            }
        }
    }
}

/// Bind the fallback store's serving descriptor
/// to the embedder an arm just built, through the concrete store
/// behind the trait object — the same downcast the RepairHygiene arm
/// uses. The fallback group constructs its store before any arm builds
/// an embedder, so the construction-time builder cannot bind it; this
/// post-build binding is what keys the store's identity checks on the
/// model that will actually produce the arm's vectors.
fn bind_fallback_serving_descriptor(
    vector_store: &Arc<dyn VectorStore>,
    embedder: &Arc<dyn crate::traits::Embedder>,
) {
    use crate::store::ladybug::LadybugStore;
    if let Some(store) =
        crate::traits::VectorStore::as_any(vector_store.as_ref()).downcast_ref::<LadybugStore>()
    {
        store.set_serving_descriptor(Some(embedder.embedding_descriptor()));
    }
}

/// Prepare the fallback store for a write arm (Add, Edit, Ingest): bind the
/// serving descriptor, then initialize the store under it.
///
/// `init` is the step that runs the store-state maintenance
/// (`maintain_store_state`): on a store recorded pristine under a
/// different model, it adopts the serving descriptor when serving
/// matches the configuration — which is exactly the descriptor a
/// fallback arm binds, because it built its embedder from the
/// configuration. Without this step the write arms dispatched
/// straight to `upsert`, whose first-write guard refuses a pristine
/// store whose recorded descriptor differs from serving with
/// restart guidance this path could never satisfy: re-running the
/// command bound and upserted again, still with no init, so the
/// demanded adoption never occurred (issue #75). The daemon write
/// half has always ordered its work this way
/// (`embed_dedup_and_upsert` inits before it embeds or upserts);
/// the fallback write arms now follow the same pattern. Read arms
/// deliberately do not use this helper: they gain no init side
/// effects they do not have today.
async fn prepare_fallback_write_store(
    vector_store: &Arc<dyn VectorStore>,
    embedder: &Arc<dyn crate::traits::Embedder>,
    namespace: &str,
) -> anyhow::Result<()> {
    bind_fallback_serving_descriptor(vector_store, embedder);
    vector_store.init(namespace).await
}

/// Whether the stdio proxy should wait for a daemon instead of spawning one.
/// Only a live holder counts: the lock file outlives the daemon, so its mere
/// presence says nothing about whether one is running.
fn proxy_should_wait_for_daemon(db_path: Option<&str>) -> bool {
    db_path.is_some_and(|p| daemon_holds_lock(std::path::Path::new(p)))
}

/// What the lock-held background monitor should do on one poll.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LockHeldRecoveryAction {
    /// Daemon answered health, or lock released; nothing to do.
    Stop,
    /// Lock still held and daemon not healthy yet; keep waiting.
    Wait,
}

/// Pure decision for the lock-held proxy monitor. Never spawns a replacement:
/// after intentional shutdown the lock is released while health is down, and
/// spawning would fight shutdown/upgrade. The next proxy start sees no lock and
/// spawns safely.
fn lock_held_recovery_action(lock_held: bool, health_ok: bool) -> LockHeldRecoveryAction {
    if health_ok || !lock_held {
        LockHeldRecoveryAction::Stop
    } else {
        LockHeldRecoveryAction::Wait
    }
}

fn spawn_detached_daemon(resolved_addr: &crate::daemon_addr::DaemonAddr) -> anyhow::Result<()> {
    let exe =
        std::env::current_exe().unwrap_or_else(|_| std::path::PathBuf::from("neurostrata-mcp"));
    let mut daemon = std::process::Command::new(exe);
    daemon
        .arg("daemon")
        .arg("--addr")
        .arg(resolved_addr.addr())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    // The daemon is shared by every session: it must never inherit the
    // starting session's identity from the environment, or every other
    // session's claim is refused (or any id passes). Identity travels
    // per call instead (#433 point 1, #517).
    crate::task::strip_host_session_env(&mut daemon);
    daemon.spawn()?;
    Ok(())
}

/// Whether a store is already present at `db_path`.
///
/// `Path::exists` follows symlinks, so a dangling store symlink would read as
/// absent and a read route would happily recreate the file behind it. Use
/// `symlink_metadata`: present-but-unparseable store shapes fail closed, they
/// are never mistaken for a fresh install (#237, #390).
fn store_path_present(db_path: &std::path::Path) -> bool {
    std::fs::symlink_metadata(db_path).is_ok()
}

/// The #390 no-open guard: a read-only fallback command with no store on
/// disk is answered without constructing one, because construction would
/// mint a bare `ladybug.db` that voids the pending setup-time model choice.
fn answers_without_opening_store(db_path: &std::path::Path, cmd: &Commands) -> bool {
    !store_path_present(db_path) && fallback_read_only_command(cmd)
}

/// Commands whose daemon-stopped fallback only reads the store.
///
/// On a fresh install they have nothing to read. Constructing a store for
/// them mints a bare `ladybug.db` with no birth record, which the next
/// interactive command reads as "has data" and voids the pending setup-time
/// model choice without ever offering it (issue #390).
///
/// Classification is per variant, never per command family: `insights
/// define/remove` and `taxonomy set-thesis/upsert-concept` mutate the store,
/// so treating the whole `Insights`/`Taxonomy` arm as a read silently reports
/// success without applying them. `export-graph` only writes an output file,
/// so it belongs in the no-open fallback alongside the other reads.
fn fallback_read_only_command(cmd: &Commands) -> bool {
    match cmd {
        Commands::Insights { action, .. } => {
            let action = action.trim().to_ascii_lowercase();
            matches!(action.as_str(), "snapshot" | "series")
        }
        Commands::Taxonomy { taxonomy } => !matches!(
            taxonomy,
            TaxonomyCommands::SetThesis { .. } | TaxonomyCommands::UpsertConcept { .. }
        ),
        // The three catalog reads answer without opening a fresh store; the
        // explicit project operator command must open (and may create) it.
        Commands::OntologyCatalog { catalog } => {
            !matches!(catalog, OntologyCatalogCommands::Project { .. })
        }
        Commands::Chat { .. }
        | Commands::Metrics { .. }
        | Commands::Graphql { .. }
        | Commands::ObjectView { .. }
        | Commands::Locate { .. }
        | Commands::DiffTour { .. }
        | Commands::ExportGraph { .. }
        | Commands::Doctor { .. }
        | Commands::Namespaces
        | Commands::List { .. } => true,
        _ => false,
    }
}

/// Whether some process holds the daemon lock right now.
///
/// A lock file that exists but cannot be checked counts as held: like the
/// `--no-open` gate (#209), "cannot show it is free" is not "free", and every
/// caller is safer waiting or refusing than starting a second daemon or
/// opening the store under a live one.
pub(crate) fn daemon_holds_lock(db_path: &std::path::Path) -> bool {
    // Read-only status probes must not create the lock file: open_daemon_lock
    // opens with .create(true), so an absent-but-unheld lock would be
    // materialized just by asking about it.
    // Only "no such file" means free: any other failure to look the file up
    // is a lock that cannot be checked, which counts as held below.
    let outcome = match std::fs::metadata(daemon_lock_path(db_path)) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return false,
        Err(e) => Err(e),
        Ok(_) => try_take_store_lock(db_path),
    };
    match outcome {
        Ok(Some(_)) => false,
        Ok(None) => true,
        Err(e) => {
            tracing::warn!(
                "daemon_holds_lock probe failed for {}, treating the lock as held: {e}",
                db_path.display()
            );
            true
        }
    }
}

/// Take the store lock for an uncoordinated copy and keep it (#241).
///
/// The `--no-open` gate used to be a point-in-time probe: it took the lock,
/// learned whether a daemon held it, and dropped the handle before the
/// first file copy. A daemon that started in between was never seen, so the
/// database, its WAL, and the checkpoint shadow could be captured at
/// different instants while every per-file check still passed.
///
/// The returned guard holds the lock until it is dropped, so a daemon that
/// starts during the copy window cannot open the store and cannot change
/// what is being copied. The lock file is created when it does not exist
/// yet: "nobody holds the lock" is decided by taking it, not by looking for
/// it.
///
/// A lock that cannot be taken is not evidence that the store is free, so
/// the failure is closed: the caller refuses instead of copying.
fn hold_store_lock_for_copy(db_path: &std::path::Path) -> anyhow::Result<std::fs::File> {
    match try_take_store_lock(db_path) {
        Ok(Some(file)) => Ok(file),
        Ok(None) => Err(anyhow::anyhow!("{}", NO_OPEN_LOCK_HELD_MESSAGE)),
        Err(e) => Err(anyhow::anyhow!(
            "Refusing the uncoordinated file copy: the store lock could not be taken ({}), so it cannot be shown that no daemon holds the store. Take a coordinated backup with `neurostrata-mcp backup <dir>` (without --no-open), or run `neurostrata-mcp shutdown` first.",
            e
        )),
    }
}

/// The configured project contexts for `root show`. No user config file
/// means no bindings; a file that exists but cannot be read or parsed is
/// reported, not shown as "none".
fn root_show_bindings() -> Result<std::collections::HashMap<String, std::path::PathBuf>, String> {
    let path = Config::default_path().map_err(|e| format!("{e:#}"))?;
    root_show_bindings_from(&path)
}

fn root_show_bindings_from(
    path: &std::path::Path,
) -> Result<std::collections::HashMap<String, std::path::PathBuf>, String> {
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(std::collections::HashMap::new());
        }
        Err(e) => return Err(format!("{}: {e}", path.display())),
        Ok(_) => {}
    }
    Config::load_from(path)
        .map(|c| c.project_contexts)
        .map_err(|e| format!("{}: {e:#}", path.display()))
}

/// The Laya trust anchor for the `laya` CLI. A missing config file falls back
/// to the shipped anchor so the fetch works before any config exists, while a
/// file that exists but cannot be read or parsed still fails closed.
fn laya_trust_anchor_from(
    path: &std::path::Path,
) -> anyhow::Result<crate::judgment::laya_onnx::LayaTrustAnchor> {
    let deduplication = match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            crate::config::DeduplicationConfig::default()
        }
        Err(e) => return Err(anyhow::anyhow!("{}: {e}", path.display())),
        Ok(_) => Config::load_from(path)?.deduplication,
    };
    crate::judgment::laya_onnx::LayaTrustAnchor::from_config(&deduplication)
}

/// Where `root show` and `root audit` read the store: a daemon that answers
/// (after the same identity check the gate makes), else the store opened here
/// while this process holds the store lock (kept in `Direct` until the read
/// is done). Never starts a daemon and never writes the store (it may create
/// the empty lock file): the store is opened only when it has no write-ahead
/// log to replay and no recovery copies an open would prune, is not
/// initialized (`init` runs DDL and store-state sidecar writes), and is only
/// read through `with_conn`, which leaves it clean, so drop does not
/// checkpoint.
enum CliReadStore {
    Daemon,
    /// The store and the held store lock.
    Direct(Arc<dyn VectorStore>, std::fs::File),
}

/// The read source for the `root` commands, or why there is none.
async fn open_cli_read_store(probe: DaemonProbe) -> Result<CliReadStore, String> {
    if probe == DaemonProbe::Responsive {
        gate_verify_daemon(
            fetch_daemon_info().await.as_ref(),
            daemon::exe_fingerprint(),
        )?;
        return Ok(CliReadStore::Daemon);
    }
    let config = Config::load().map_err(|e| format!("the config could not be read: {e}"))?;
    if !config.db_path.exists() {
        return Err(format!("no store at {}", config.db_path.display()));
    }
    // The store lock is taken and held until the read is done, as
    // `hold_store_lock_for_copy` does: a daemon that starts after a mere probe
    // could write a log between the checks below and the open. Taking it
    // creates the empty lock file when it is missing.
    let lock = match try_take_store_lock(&config.db_path) {
        Ok(Some(file)) => file,
        Ok(None) => return Err("no daemon, store locked".to_string()),
        Err(e) => return Err(format!("the store lock could not be taken: {e}")),
    };
    if probe == DaemonProbe::Silent {
        return Err(format!(
            "nothing answered on {} within 500ms, so a daemon may be busy; not opening the store",
            resolved_daemon_addr().addr()
        ));
    }
    // Opening a store with a write-ahead log left behind replays it, which
    // writes; only a store closed cleanly is opened here.
    for suffix in [".wal", ".wal.checkpoint"] {
        let mut wal = config.db_path.clone().into_os_string();
        wal.push(suffix);
        if std::fs::metadata(&wal).is_ok_and(|m| m.len() > 0) {
            return Err(format!(
                "the store has a write-ahead log to replay ({}); opening it would write",
                std::path::Path::new(&wal).display()
            ));
        }
    }
    // Every open prunes old write-ahead-log recovery copies beyond the
    // retention count; skip the open when it would remove one.
    let keep = LadybugStore::configured_snapshot_retention_count().max(1);
    if crate::storage::snapshot::list_wal_recovery_artifacts(&config.db_path).len() > keep {
        return Err(
            "opening the store would prune old write-ahead-log recovery copies".to_string(),
        );
    }
    let dimensions =
        embed::configured_dimensions().map_err(|e| format!("the store could not be read: {e}"))?;
    let store = LadybugStore::new(config.db_path.to_string_lossy().to_string(), dimensions)
        .map_err(|e| format!("the store could not be read: {e}"))?;
    Ok(CliReadStore::Direct(Arc::new(store), lock))
}

/// One read op on the daemon's `/cli/read`.
async fn cli_read_op(
    body: serde_json::Value,
    timeout: std::time::Duration,
) -> Result<serde_json::Value, String> {
    let res = daemon_http_client()
        .post(resolved_daemon_addr().url("/cli/read"))
        .json(&body)
        .timeout(timeout)
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if !res.status().is_success() {
        return Err(format!("the daemon answered {} on /cli/read", res.status()));
    }
    res.json::<serde_json::Value>()
        .await
        .map_err(|e| e.to_string())
}

/// The registry's cached root for `root show`, read from [`open_cli_read_store`].
async fn root_show_cached_root(
    probe: DaemonProbe,
    namespace: &str,
) -> crate::root_marker::CachedRoot {
    use crate::root_marker::CachedRoot;
    match open_cli_read_store(probe).await {
        Err(e) => CachedRoot::Unknown(e),
        Ok(CliReadStore::Daemon) => match cli_read_op(
            serde_json::json!({ "op": "project_root", "namespace": namespace }),
            std::time::Duration::from_secs(10),
        )
        .await
        {
            Ok(v) => CachedRoot::Known(v["project_root"].as_str().map(str::to_string)),
            Err(e) => CachedRoot::Unknown(format!("daemon: {e}")),
        },
        Ok(CliReadStore::Direct(store, _lock)) => {
            let namespace = crate::server::resolve_namespace(&store, namespace).await;
            match crate::registry::cached_project_root(&store, &namespace).await {
                Ok(root) => CachedRoot::Known(root),
                Err(e) => CachedRoot::Unknown(format!("the store could not be read: {e}")),
            }
        }
    }
}

/// [`crate::root_marker::RootRegistry`] over an answering daemon: reads go
/// through `/cli/read` (`project_root`, `list`), and the only write is
/// `/cli/root`'s `cache_root`. All file work stays in this process.
struct DaemonRootRegistry;

impl DaemonRootRegistry {
    /// The namespace as the store spells it (matched case-insensitively) and
    /// its cached root.
    async fn project_root(namespace: &str) -> Result<(String, Option<String>), String> {
        let v = cli_read_op(
            serde_json::json!({ "op": "project_root", "namespace": namespace }),
            std::time::Duration::from_secs(10),
        )
        .await
        .map_err(|e| format!("daemon: {e}"))?;
        Ok((
            v["namespace"].as_str().unwrap_or(namespace).to_string(),
            v["project_root"].as_str().map(str::to_string),
        ))
    }
}

#[async_trait::async_trait]
impl crate::root_marker::RootRegistry for DaemonRootRegistry {
    async fn cached_root(&self, namespace: &str) -> Result<Option<String>, String> {
        Ok(Self::project_root(namespace).await?.1)
    }

    async fn rows(&self, namespace: &str) -> Result<Vec<crate::traits::SearchResult>, String> {
        let (namespace, _) = Self::project_root(namespace).await?;
        let v = cli_read_op(
            serde_json::json!({ "op": "list", "namespace": namespace }),
            std::time::Duration::from_secs(120),
        )
        .await
        .map_err(|e| format!("daemon: {e}"))?;
        serde_json::from_value(v["rows"].clone()).map_err(|e| e.to_string())
    }

    async fn set_root(&self, namespace: &str, root: &std::path::Path) -> Result<(), String> {
        let res = daemon_http_client()
            .post(resolved_daemon_addr().url("/cli/root"))
            .json(&serde_json::json!({
                "op": "cache_root",
                "namespace": namespace,
                "root": root.to_string_lossy(),
            }))
            .timeout(std::time::Duration::from_secs(30))
            .send()
            .await
            .map_err(|e| format!("daemon: {e}"))?;
        let status = res.status();
        if !status.is_success() {
            let body = res.text().await.unwrap_or_default();
            return Err(format!(
                "the daemon answered {status} on /cli/root: {}",
                body.trim()
            ));
        }
        match res.json::<serde_json::Value>().await {
            Ok(v) if v["ok"].as_bool() == Some(true) => Ok(()),
            Ok(_) => Err("the daemon could not write the registry row".to_string()),
            Err(e) => Err(format!("daemon: {e}")),
        }
    }
}

/// A registry that also owns the store lock. The lock is taken before the
/// daemon probe and held until the registry is dropped, so a daemon that
/// starts in the probe/open/write window cannot take its own lock and race
/// the marker writer on the store (#382 ROOT-2).
struct LockedRootRegistry {
    inner: Box<dyn crate::root_marker::RootRegistry>,
    /// Kept until `finish` and drop, then the OS releases it even on a crash.
    _lock: Option<std::fs::File>,
}

#[async_trait::async_trait]
impl crate::root_marker::RootRegistry for LockedRootRegistry {
    async fn cached_root(&self, namespace: &str) -> Result<Option<String>, String> {
        self.inner.cached_root(namespace).await
    }
    async fn rows(&self, namespace: &str) -> Result<Vec<crate::traits::SearchResult>, String> {
        self.inner.rows(namespace).await
    }
    async fn set_root(&self, namespace: &str, root: &std::path::Path) -> Result<(), String> {
        self.inner.set_root(namespace, root).await
    }
    async fn finish(&self) {
        self.inner.finish().await;
    }
}

/// The registry the marker writers (`root set`, `hooks install`) use: the
/// answering daemon, else the store opened here under a held store lock.
/// Never starts a daemon.
async fn open_cli_root_registry(
    probe: DaemonProbe,
) -> Result<Box<dyn crate::root_marker::RootRegistry>, String> {
    if probe == DaemonProbe::Responsive {
        gate_verify_daemon(
            fetch_daemon_info().await.as_ref(),
            daemon::exe_fingerprint(),
        )?;
        return Ok(Box::new(DaemonRootRegistry));
    }
    let config = Config::load().map_err(|e| format!("the config could not be read: {e}"))?;
    // Take the lock before probing/opening, not after: a daemon starting in
    // between then fails to take its own lock and cannot write concurrently.
    let lock = match open_daemon_lock(&config.db_path) {
        Ok(file) => match file.try_lock() {
            Ok(()) => Some(file),
            Err(std::fs::TryLockError::WouldBlock) => {
                return Err("no daemon answered and the store is locked".to_string());
            }
            Err(std::fs::TryLockError::Error(e)) => {
                return Err(format!("the store lock could not be taken: {e}"));
            }
        },
        Err(e) => {
            return Err(format!(
                "the store lock could not be opened ({}): {e}",
                daemon_lock_path(&config.db_path).display()
            ));
        }
    };
    if probe == DaemonProbe::Silent {
        return Err(format!(
            "nothing answered on {} within 500ms, so a daemon may be busy; not opening the store",
            resolved_daemon_addr().addr()
        ));
    }
    let embedder = embed::build_embedder().ok();
    if embedder.is_none() && !store_path_present(&config.db_path) {
        // #390: with no embedder to bind, init cannot record a birth
        // identity. Opening here would mint a bare store and void the
        // pending setup choice before it is ever offered. The normal
        // fresh-install path builds the embedder and records as designed.
        return Err(
            "the embedding model could not be built and no store exists yet; complete setup before writing root markers"
                .to_string(),
        );
    }
    let dimensions = embed::configured_dimensions()
        .map_err(|e| format!("the store could not be opened: {e}"))?;
    let store = LadybugStore::new(config.db_path.to_string_lossy().to_string(), dimensions)
        .map_err(|e| format!("the store could not be opened: {e}"))?;
    let store: Arc<dyn VectorStore> = Arc::new(store);
    // A pristine database has no schema: `new` opens it but leaves `init` to
    // create the tables. Registry calls query Memory immediately, so prepare
    // the direct writer the same way the fallback write arms do before
    // handing it to a registry.
    if let Some(emb) = &embedder {
        bind_fallback_serving_descriptor(&store, emb);
    }
    store
        .init("global")
        .await
        .map_err(|e| format!("the store could not be initialized: {e}"))?;
    Ok(Box::new(LockedRootRegistry {
        inner: Box::new(crate::root_marker::StoreRegistry {
            store,
            emb: embedder,
            checkpoint: true,
        }),
        _lock: lock,
    }))
}

/// `root set`: the file work here, the cache through the daemon or the store.
async fn run_root_set(args: &crate::root_marker::RootSetArgs) -> Result<Vec<String>, String> {
    let registry = open_cli_root_registry(probe_daemon().await).await?;
    let result = crate::root_marker::root_set_with(registry.as_ref(), args, None).await;
    registry.finish().await;
    result
}

/// What `hooks install` printed and its exit code.
#[derive(Debug, Default)]
struct HooksInstallReport {
    code: i32,
    out: Vec<String>,
    err: Vec<String>,
}

/// `hooks install` in the git checkout `root`, run from `caller_dir`: the
/// marker step (the namespace resolved from this process's environment; the
/// registry opened by `open_registry` only when a namespace is known), then
/// the hooks and plugins. Another namespace's marker, or a split subfolder
/// of another namespace around `caller_dir`, installs nothing (exit 1); every
/// other marker outcome still installs the hooks. A cached root that could
/// not be set exits 1 after installing.
async fn run_hooks_install<F>(
    root: &std::path::Path,
    caller_dir: &std::path::Path,
    force: bool,
    namespace: Option<&str>,
    open_registry: impl FnOnce() -> F,
) -> HooksInstallReport
where
    F: std::future::Future<Output = Result<Box<dyn crate::root_marker::RootRegistry>, String>>,
{
    use crate::root_marker::SetupMarker;
    use crate::task::harness_plugins::ConfigNamespace;
    let mut report = HooksInstallReport::default();
    let named = namespace.is_some();
    let namespace = match namespace {
        Some(ns) => Ok(ns.to_string()),
        None => crate::task::harness_plugins::explicit_namespace(root),
    };
    // A split subfolder around the caller (a deeper marker than the checkout
    // top's) whose namespace is not the one being installed, or whose
    // checkout top belongs to another namespace: the hooks are the checkout
    // top's, so the caller is sent there (replacing a marker would not help).
    if let (Ok(ns), Ok(Some(split))) =
        (&namespace, crate::root_marker::find_root_marker(caller_dir))
    {
        // `relative_to_on_disk` answers only for a folder strictly below.
        let deeper = crate::paths::relative_to_on_disk(
            &split.root.to_string_lossy(),
            &root.to_string_lossy(),
        )
        .is_some();
        let top_is_other = matches!(
            crate::root_marker::find_root_marker(root),
            Ok(Some(top)) if !top.config.namespace.eq_ignore_ascii_case(ns)
        );
        if deeper && (!split.config.namespace.eq_ignore_ascii_case(ns) || top_is_other) {
            report.err.push(format!(
                "{} is inside {}, a split subfolder of namespace {} ({}). `hooks install` works on the \
                 checkout top {}, so nothing was installed for {ns}. Run `neurostrata-mcp hooks install` from {}.",
                caller_dir.display(),
                split.root.display(),
                split.config.namespace,
                split.root.join(crate::root_marker::ROOT_CONFIG_REL).display(),
                root.display(),
                root.display()
            ));
            report.code = 1;
            return report;
        }
    }
    // The marker step refuses with OtherNamespace when a marker of a different
    // namespace already applies here, and that refusal installs nothing (no
    // hooks, no plugins). Decide that before installing hooks so moving the
    // hook install earlier does not leave hooks behind on that refusal.
    if let Ok(ns) = &namespace
        && let Ok(Some(found)) = crate::root_marker::find_root_marker(root)
        && !found.config.namespace.eq_ignore_ascii_case(ns)
    {
        report.err.push(
            SetupMarker::OtherNamespace(found.config.namespace.clone())
                .message(ns, root)
                .unwrap_or_default(),
        );
        report.code = 1;
        return report;
    }
    // Install the hooks BEFORE publishing a marker. A linked worktree whose
    // hooks cannot be installed must not be left with a marker and a cache
    // already moved to it (#381 F2).
    let target = match install_pre_push_hook(root, force) {
        Ok(target) => target,
        Err(e) => {
            report.err.push(e.to_string());
            report.code = 1;
            return report;
        }
    };
    let _ = install_pre_commit_hook(root);
    let chosen: Option<String> = namespace.as_ref().ok().cloned();
    let (message, marker_root, failed) = match namespace {
        Err(candidates) => (
            SetupMarker::AskNamespace(candidates).message("", root),
            None,
            false,
        ),
        Ok(ns) => match open_registry().await {
            Err(why) => (
                Some(format!("No .NeuroStrata/config.json written: {why}.")),
                None,
                false,
            ),
            Ok(registry) => {
                let outcome =
                    crate::root_marker::ensure_marker_with(registry.as_ref(), root, Some(&ns))
                        .await;
                registry.finish().await;
                if !outcome.installs_plugins() {
                    report.err.extend(outcome.message(&ns, root));
                    report.code = 1;
                    return report;
                }
                (
                    outcome.message(&ns, root),
                    outcome.root().map(std::path::Path::to_path_buf),
                    outcome.failed(),
                )
            }
        },
    };
    // The harness configs get the namespace the marker step used:
    // `--namespace` goes into every config; a namespace a marker now covers
    // the checkout for goes into configs that name none. Otherwise (the step
    // asked, or wrote no marker) a config gets a namespace only from an
    // explicit source, never the ledger or the folder name.
    let refreshed: Option<String>;
    let config_namespace = match (&chosen, named, marker_root.is_some()) {
        (Some(ns), true, _) => ConfigNamespace::Set(ns),
        (Some(ns), false, true) => ConfigNamespace::Keep(Some(ns)),
        _ => {
            refreshed = match crate::task::harness_plugins::namespace_for_refresh(root, true) {
                Ok(ns) => ns,
                Err(e) => {
                    report
                        .err
                        .push(format!("warning: harness configs left as they are: {e}"));
                    None
                }
            };
            ConfigNamespace::Keep(refreshed.as_deref())
        }
    };
    let _ =
        crate::task::harness_plugins::auto_install_detected_plugins(root, config_namespace, None);
    report.out.push(format!(
        "Installed the NeuroStrata task gate at {} (plus pre-commit ledger and detected harness plugins).",
        target.display()
    ));
    if failed {
        report.err.extend(message);
        report.code = 1;
    } else {
        report.out.extend(message);
    }
    report.out.extend(
        marker_root
            .as_deref()
            .and_then(crate::root_marker::commit_advice),
    );
    report
}

/// `root audit`: the root is the marker's when it names the audited
/// namespace, else the namespace's cached root; the rows come from the daemon
/// or the store opened read-only, as `root show` reads them. Returns the exit
/// code.
async fn run_root_audit(
    dir: Option<&std::path::PathBuf>,
    namespace: Option<&str>,
    for_root: Option<&std::path::PathBuf>,
    json: bool,
) -> anyhow::Result<i32> {
    let cwd = std::env::current_dir()?;
    let planned = match for_root {
        Some(p) => {
            let p = cwd.join(p);
            if !p.is_dir() {
                anyhow::bail!("--for-root {} is not an existing folder", p.display());
            }
            Some(dunce::canonicalize(&p).unwrap_or(p))
        }
        None => None,
    };
    let dir = dir.map(|d| cwd.join(d)).unwrap_or(cwd);
    if !dir.exists() {
        anyhow::bail!("{} does not exist", dir.display());
    }
    let dir = dunce::canonicalize(&dir).unwrap_or(dir);
    let folder = match dir.parent() {
        Some(parent) if dir.is_file() => parent.to_path_buf(),
        _ => dir.clone(),
    };
    let found = match crate::root_marker::find_root_marker(&folder) {
        Ok(found) => found,
        Err((path, reason)) => {
            anyhow::bail!("the root marker {} is unreadable: {reason}", path.display())
        }
    };
    let requested = match (namespace, &found) {
        (Some(ns), _) => ns.to_string(),
        (None, Some(found)) => found.config.namespace.clone(),
        (None, None) => crate::task::harness_plugins::resolve_namespace(&folder)
            .map(|resolved| resolved.namespace)
            .map_err(|e| anyhow::anyhow!("root audit: {e}"))?,
    };
    let source = open_cli_read_store(probe_daemon().await)
        .await
        .map_err(|e| anyhow::anyhow!("root audit cannot read the store: {e}"))?;
    // The namespace as stored (matched case-insensitively) and its cached root.
    let (namespace, cached) = match &source {
        CliReadStore::Daemon => {
            let v = cli_read_op(
                serde_json::json!({ "op": "project_root", "namespace": requested }),
                std::time::Duration::from_secs(10),
            )
            .await
            .map_err(|e| anyhow::anyhow!("root audit cannot read the store: daemon: {e}"))?;
            (
                v["namespace"].as_str().unwrap_or(&requested).to_string(),
                v["project_root"].as_str().map(str::to_string),
            )
        }
        CliReadStore::Direct(store, _) => {
            let ns = crate::server::resolve_namespace(store, &requested).await;
            let cached = crate::registry::cached_project_root(store, &ns).await?;
            (ns, cached)
        }
    };
    let root = match &found {
        Some(found) if found.config.namespace.eq_ignore_ascii_case(&namespace) => {
            found.root.clone()
        }
        _ => match cached.filter(|r| crate::paths::is_usable_root(r)) {
            Some(root) => std::path::PathBuf::from(root),
            None => anyhow::bail!(
                "no root for namespace '{namespace}': no .NeuroStrata/config.json for it applies to {} \
                 and it has no usable cached root. Run `neurostrata-mcp root show` to see what applies.",
                folder.display()
            ),
        },
    };
    // A config that cannot be read is an error: dropping its bindings would
    // turn refs bound to another root into fixable rows. A missing one has
    // no bindings.
    let bindings = root_show_bindings()
        .map_err(|e| anyhow::anyhow!("root audit cannot read the config: {e}"))?;
    let report = match source {
        CliReadStore::Daemon => {
            let v = cli_read_op(
                serde_json::json!({ "op": "list", "namespace": namespace }),
                std::time::Duration::from_secs(120),
            )
            .await
            .map_err(|e| anyhow::anyhow!("root audit cannot read the store: daemon: {e}"))?;
            let rows: Vec<crate::traits::SearchResult> = serde_json::from_value(v["rows"].clone())?;
            crate::root_audit::audit_rows_for(
                &rows,
                &namespace,
                &root,
                planned.as_deref(),
                &bindings,
            )
        }
        CliReadStore::Direct(store, _lock) => {
            crate::root_audit::audit_namespace(
                &store,
                &namespace,
                &root,
                planned.as_deref(),
                &bindings,
            )
            .await?
        }
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!("root: {}", root.display());
        if let Some(planned) = &planned {
            println!("planned root: {}", planned.display());
        }
        println!("namespace: {namespace}\n");
        println!("{}", report.to_text());
    }
    Ok(report.exit_code())
}

/// A daemon that holds the database but did not answer the probe is busy, not
/// gone, and opening the database from here would contend with its writer. An
/// answering daemon is not busy in this sense: it can be asked to do the work.
fn daemon_busy(probe: DaemonProbe, lock_held: bool) -> bool {
    lock_held && probe != DaemonProbe::Responsive
}

/// The gate's exit code: verdict known -> 0/1; verdict unavailable -> strict
/// blocks (1), otherwise 2 (section 5.1). The hook only blocks on 1, so the
/// non-strict infra path warns and lets the push through.
fn gate_exit_code(ok: Option<bool>, strict: bool) -> i32 {
    match ok {
        Some(true) => 0,
        Some(false) => 1,
        None => {
            if strict {
                1
            } else {
                2
            }
        }
    }
}

/// The gate CLI's half of the SKIP_GATE definition: the escape hatch is
/// honored only for the exact value "1" — "0", "false", "yes", and empty
/// all run the gate. The installed pre-push hook carries the same
/// definition in shell; the two homes must never drift (the Task 4 tests
/// pin both).
fn skip_gate_value_skips(value: Option<&str>) -> bool {
    value == Some("1")
}

/// The full commit id `rev` names in `root`'s repository, or None when it
/// names no commit.
fn resolve_commit(root: &std::path::Path, rev: &str) -> Option<String> {
    // An option-like value is never a commit name; refused before git sees it.
    if rev.starts_with('-') {
        return None;
    }
    let spec = format!("{rev}^{{commit}}");
    std::process::Command::new("git")
        .current_dir(root)
        .args(["rev-parse", "--verify", "--quiet", &spec])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Where `task gate --strict` looks for docs/manifest.json. With `--rev` the
/// repository root: the hook may run from a nested folder, which has no
/// manifest. Without it the folder the gate runs from, as before #1076.
fn doc_gate_root(
    rev_given: bool,
    cwd: &std::path::Path,
    toplevel: Option<std::path::PathBuf>,
) -> std::path::PathBuf {
    match toplevel {
        Some(top) if rev_given => top,
        _ => cwd.to_path_buf(),
    }
}

/// The enclosing git work tree, or None outside one.
fn git_toplevel() -> Option<std::path::PathBuf> {
    let out = std::process::Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let path = String::from_utf8(out.stdout).ok()?;
    let path = path.trim();
    if path.is_empty() {
        None
    } else {
        Some(std::path::PathBuf::from(path))
    }
}

/// Section 5.1, path 2: no daemon to ask, so open the database for the
/// metadata-only read. Dimensions come from config -- loading the embedding
/// model would turn a `git push` into a model download.
fn task_gate_request(
    namespace: &str,
    strict: bool,
    scope: &crate::task::gate::GateScope,
) -> serde_json::Value {
    serde_json::json!({
        "namespace": namespace,
        "strict": strict,
        "scope": scope,
    })
}

async fn direct_report(
    config: &Config,
    namespace: &str,
    scope: Option<&crate::task::gate::GateScope>,
) -> Result<crate::task::gate::GateReport, String> {
    // #390: the hook gate/report path is metadata-only and must work on a
    // fresh install without minting a bare store file. No store means no
    // tasks to judge, so an empty (passing) report is the truthful answer.
    // This check precedes even the dimension lookup so nothing on this path
    // touches the store or loads a model.
    if !store_path_present(&config.db_path) {
        return Ok(crate::task::gate::GateReport::default());
    }
    let dimensions = embed::configured_dimensions().map_err(|e| {
        format!(
            "the configured embedding dimensions could not be read: {}",
            e
        )
    })?;
    let store: Arc<dyn VectorStore> = Arc::new(
        LadybugStore::new(config.db_path.to_string_lossy().to_string(), dimensions)
            .map_err(|e| format!("the database could not be opened: {}", e))?,
    );
    store
        .init(namespace)
        .await
        .map_err(|e| format!("the schema could not be opened: {}", e))?;
    let namespace = crate::server::resolve_namespace(&store, namespace).await;
    crate::task::gate::run_scoped(&store, &namespace, scope)
        .await
        .map_err(|e| format!("the gate could not list the tasks: {}", e))
}

/// The CLI names ingested files relative to where it runs, as CLI-readme.md
/// documents: `ingest ./src` from a project yields `src/lib.rs`. An absolute
/// path to a subdirectory of the working directory is the same request written
/// out in full, so it is walked as that relative path. The working directory
/// itself stays absolute, so its root node is named the way the GUI names it.
fn cli_ingest_root(dir: &str) -> String {
    let path = std::path::Path::new(dir);
    if path.is_absolute()
        && let Ok(cwd) = std::env::current_dir()
        && let Ok(rest) = path.strip_prefix(&cwd)
        && !rest.as_os_str().is_empty()
    {
        return rest.to_string_lossy().to_string();
    }
    dir.to_string()
}

const DAEMON_BUSY_MESSAGE: &str = "A NeuroStrata daemon holds the database but did not answer within 500ms, so it is busy rather than gone, and opening the database from here would contend with it. Retry in a moment, or run `neurostrata-mcp shutdown` and let it finish.";

/// Refuse a destination that belongs to the internal ingest staging machinery.
///
/// Shared by every CLI ingest arm so the refusal carries the same message
/// wherever the destination is named (issue #417).
fn reject_reserved_ingest_destination(namespace: &str) -> anyhow::Result<()> {
    if crate::traits::is_reserved_ingest_destination(namespace) {
        anyhow::bail!(
            "ingest destination uses the reserved internal staging namespace '{}'; choose a different namespace",
            namespace
        );
    }
    Ok(())
}

/// The `ingest --dry-run` arm: a read-only preview that never opens a store.
///
/// The reserved-destination guard runs before the schema or the operator's
/// tree is read, so a reserved namespace is refused identically whether or not
/// that tree exists (issue #417).
async fn run_ingest_dry_run(
    namespace: &str,
    dir: &str,
    schema_path: Option<&str>,
    dry_run_mode: &str,
) -> anyhow::Result<()> {
    run_ingest_dry_run_with(
        namespace,
        dir,
        schema_path,
        dry_run_mode,
        |path, schema, mode| async move {
            crate::parser::ingest::dry_run_directory(&path, &schema, &mode).await
        },
    )
    .await
}

/// Same dry-run path with an injectable tree walk. The injection exists so a
/// test can observe whether the walk was invoked; the reserved-destination
/// refusal still runs before any schema read or filesystem access.
async fn run_ingest_dry_run_with<F, Fut>(
    namespace: &str,
    dir: &str,
    schema_path: Option<&str>,
    dry_run_mode: &str,
    walk: F,
) -> anyhow::Result<()>
where
    F: FnOnce(std::path::PathBuf, crate::parser::schema::ParserSchema, String) -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<String>>,
{
    reject_reserved_ingest_destination(namespace)?;
    let dir_str = cli_ingest_root(dir);
    let dir_path_owned = std::path::PathBuf::from(&dir_str);
    let schema_str = if let Some(path) = schema_path {
        std::fs::read_to_string(path).unwrap_or_else(|e| {
            eprintln!("Failed to read schema from {}: {}", path, e);
            std::process::exit(1);
        })
    } else {
        include_str!("schema.json").to_string()
    };
    let schema = match crate::parser::schema::ParserSchema::load(&schema_str) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("Failed to load schema: {}", e);
            return Err(e);
        }
    };
    let report = walk(dir_path_owned, schema, dry_run_mode.to_string()).await?;
    println!("Namespace: {}", namespace);
    println!("{}", report);
    Ok(())
}

/// Refusal for `backup --no-open` while the daemon lock is held (#209). The
/// copy is uncoordinated: the mmapped database, its WAL, and the checkpoint
/// shadow would be read at different instants while the daemon may be
/// mid-checkpoint, producing a snapshot that verifies but cannot be restored.
const NO_OPEN_LOCK_HELD_MESSAGE: &str = "Refusing --no-open while a process holds the store lock: the store may be mid-checkpoint, so the database, its write-ahead log, and the checkpoint shadow could be copied at different instants. Take a coordinated backup instead with `neurostrata-mcp backup <dir>` (without --no-open), or run `neurostrata-mcp shutdown` and take the no-open copy once it has exited.";

/// What `hooks install` writes, and where: the scaffolded hook text — the
/// same bytes the task-setup payload ships — into the directory git
/// actually runs hooks from (`git_hooks_dir`, which honors
/// `core.hooksPath`). One hook text, one resolution; there is no second
/// copy in this binary. Returns the installed hook's path; `Err` carries
/// the user-facing refusal (a pre-push hook NeuroStrata did not write,
/// and no `--force`).
///
/// Mesh piggyback (spec §"Hooks"), slice 7 decision: the mesh enqueue is
/// deliberately NOT installed into this hook. Hooks are unreliable (spec:
/// not inherited by clones, conflict with hook managers), rewriting the
/// hook would not retrofit already-installed hooks, and the gate stays
/// single-purpose. `neurostrata-mcp mesh sync-enqueue` (hidden CLI,
/// pull-then-push, one line, always exit 0) is the hook TARGET for sites
/// that opt in; manual wiring line, if wanted:
///   printf '\nneurostrata-mcp mesh sync-enqueue >/dev/null 2>&1 || true\n' >> .git/hooks/pre-push
/// Manual push/pull remains first-class either way.
fn install_pre_push_hook(
    root: &std::path::Path,
    force: bool,
) -> anyhow::Result<std::path::PathBuf> {
    let hooks_dir = crate::task::git_hooks_dir(root);
    if !hooks_dir.is_dir() {
        std::fs::create_dir_all(&hooks_dir)?;
    }
    let target = hooks_dir.join("pre-push");
    // Overwriting our own hook needs no flag: --force is for
    // a pre-push somebody else wrote.
    let ours = std::fs::read_to_string(&target)
        .map(|content| crate::task::is_ours_hook(&content))
        .unwrap_or(false);
    if target.exists() && !ours && !force {
        anyhow::bail!(
            "{} already exists and was not written by NeuroStrata.\nRe-run with --force to replace it with the NeuroStrata task gate:\n  neurostrata-mcp hooks install --force",
            target.display()
        );
    }
    // Back up any existing hook before overwriting (best-effort).
    if target.exists() {
        let backup = hooks_dir.join("pre-push.bak");
        if let Err(e) = std::fs::copy(&target, &backup) {
            eprintln!(
                "Warning: failed to back up existing hook to {}: {e}",
                backup.display()
            );
        }
    }
    std::fs::write(&target, crate::task::SCAFFOLDED_PRE_PUSH_HOOK)?;
    set_hook_executable(&target)?;
    Ok(target)
}

/// Mark a freshly-written hook file as executable. Git on POSIX runs a hook
/// only when the mode bit is set; on Windows it uses the filename
/// (`.git/hooks/<name>` without an extension, executed through Git Bash)
/// rather than POSIX permissions, so the helper is a no-op there. Gating
/// the Unix-only `PermissionsExt` import keeps the Windows build green.
#[cfg(unix)]
fn set_hook_executable(path: &std::path::Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
}

#[cfg(not(unix))]
fn set_hook_executable(_path: &std::path::Path) -> std::io::Result<()> {
    Ok(())
}

/// Install the pre-commit hook; non-git repos skip this (session ledger is primary mechanism).
fn install_pre_commit_hook(root: &std::path::Path) -> anyhow::Result<std::path::PathBuf> {
    let hooks_dir = crate::task::git_hooks_dir(root);
    if !hooks_dir.is_dir() {
        std::fs::create_dir_all(&hooks_dir)?;
    }
    let target = hooks_dir.join("pre-commit");
    // A pre-existing hook we did not scaffold is the user's; back it up
    // rather than silently destroying it by overwriting.
    if target.exists() {
        let existing = std::fs::read_to_string(&target)?;
        if !crate::task::is_ours_hook(&existing) {
            let backup = hooks_dir.join("pre-commit.bak");
            std::fs::copy(&target, &backup)?;
            eprintln!(
                "Backed up an existing (foreign) pre-commit hook to {}",
                backup.display()
            );
        }
    }
    std::fs::write(&target, crate::task::SCAFFOLDED_PRE_COMMIT_HOOK)?;
    set_hook_executable(&target)?;
    Ok(target)
}

/// Records how the daemon's final checkpoint went, for `shutdown` to report.
/// Written while the lock is still held, so the report is in place before
/// `shutdown` can see the lock go.
fn record_final_checkpoint(db_path: &std::path::Path, outcome: &anyhow::Result<()>) {
    if DAEMON_LOCK.get().is_none() {
        return;
    }
    let report = match outcome {
        Ok(()) => FINAL_CHECKPOINT_OK.to_string(),
        Err(e) => format!("error: {}", e),
    };
    // A current daemon's own report supersedes any legacy report parked by
    // an earlier takeover; leaving it would let a later shutdown read a
    // checkpoint from a daemon that is long gone.
    let _ = std::fs::remove_file(daemon_legacy_report_path(db_path));
    write_final_checkpoint_report(db_path, &report);
    // Still holding the lock: no other daemon has written its id yet. With the
    // id gone, the next daemon reads as starting until it writes its own,
    // instead of as this one.
    let _ = std::fs::remove_file(daemon_pid_path(db_path));
}

/// Replace the exit report with `<pid>\n<report>` as its whole content.
/// `File::create` truncates, so a shorter report never inherits the tail of a
/// longer earlier one; `sync_all` makes it durable before `shutdown` reads it.
fn write_final_checkpoint_report(db_path: &std::path::Path, report: &str) {
    use std::io::Write;
    let report = format!("{}\n{}", std::process::id(), report);
    let path = daemon_exit_report_path(db_path);
    let written = std::fs::File::create(&path).and_then(|mut file| {
        file.write_all(report.as_bytes())
            .and_then(|()| file.sync_all())
    });
    if let Err(e) = written {
        tracing::warn!(
            "final checkpoint report write to {} failed: {e}",
            path.display()
        );
    }
}

/// Rows from a plain listing, with no generation pinning: they may include
/// superseded history. The newtype is the guardrail -- a caller holding these
/// cannot mistake them for a pinned snapshot (N-D2).
struct UnpinnedRows(Vec<SearchResult>);

impl UnpinnedRows {
    fn len(&self) -> usize {
        self.0.len()
    }

    fn into_rows(self) -> Vec<SearchResult> {
        self.0
    }
}

/// Read-only queries against the store, transparently proxied to the daemon
/// when one is running (guinea-pig BUG-8): `doctor`, `list` and `namespaces`
/// are documented as changing nothing and must work while the system is up.
/// The proxy holds no engine handle -- that is the whole point.
enum ReadSource {
    Direct(Arc<dyn VectorStore>),
    Daemon,
}

impl ReadSource {
    async fn namespaces(&self) -> anyhow::Result<Vec<String>> {
        match self {
            ReadSource::Direct(s) => s.list_namespaces().await,
            ReadSource::Daemon => {
                let res = daemon_http_client()
                    .post(resolved_daemon_addr().url("/cli/read"))
                    .json(&serde_json::json!({ "op": "namespaces" }))
                    .send()
                    .await?;
                if !res.status().is_success() {
                    anyhow::bail!("daemon /cli/read returned HTTP {}", res.status());
                }
                let v: serde_json::Value = res.json().await?;
                Ok(serde_json::from_value(v["namespaces"].clone())?)
            }
        }
    }

    /// Plain rows from the store, with no generation pinning: superseded
    /// history may be among them. A distinct type so a caller cannot pass
    /// them where a pinned snapshot is required (N-D2) -- use
    /// [`ReadSource::list_with_active_generations`] for that.
    async fn list(&self, namespace: &str) -> anyhow::Result<UnpinnedRows> {
        match self {
            ReadSource::Direct(s) => Ok(UnpinnedRows(s.list(namespace, None, None).await?)),
            // A plain listing needs only the rows: it never reads the
            // generation set, so it must not fail on that extra field (A-N2).
            ReadSource::Daemon => {
                let reply = daemon_list_reply(namespace).await?;
                Ok(UnpinnedRows(daemon_rows_from_reply(&reply)?))
            }
        }
    }

    async fn list_with_active_generations(
        &self,
        namespace: &str,
    ) -> anyhow::Result<(Vec<SearchResult>, std::collections::HashSet<u64>)> {
        match self {
            ReadSource::Direct(s) => {
                // Bracket the row read with the generation set (bounded
                // retries, then fail closed) so a concurrent publication
                // cannot make doctor print a transient view (F1).
                crate::diagnostic::classify::read_pinned_snapshot(s.as_ref(), namespace).await
            }
            ReadSource::Daemon => {
                let reply = daemon_list_reply(namespace).await?;
                let rows = daemon_rows_from_reply(&reply)?;
                let active = pinned_generations_from_daemon_list(namespace, &reply)?;
                Ok((rows, active))
            }
        }
    }
}

/// The daemon `/cli/read` `list` reply, shared by callers that need only the
/// rows and by those that also pin the live generation set.
async fn daemon_list_reply(namespace: &str) -> anyhow::Result<serde_json::Value> {
    let res = daemon_http_client()
        .post(resolved_daemon_addr().url("/cli/read"))
        .json(&serde_json::json!({ "op": "list", "namespace": namespace }))
        .send()
        .await?;
    if !res.status().is_success() {
        anyhow::bail!("daemon /cli/read returned HTTP {}", res.status());
    }
    Ok(res.json().await?)
}

fn daemon_rows_from_reply(reply: &serde_json::Value) -> anyhow::Result<Vec<SearchResult>> {
    serde_json::from_value(reply["rows"].clone())
        .map_err(|e| anyhow::anyhow!("daemon /cli/read list rows could not be parsed: {e}"))
}

/// Read the pinned generation set out of a daemon `list` reply.
///
/// Field presence and parseability are the contract, not emptiness: an
/// absent field means a stale daemon that cannot pin the live set, and an
/// unparseable one means a broken reply. Collapsing either to an empty set
/// would make `KnownIds::build` skip generation filtering and silently index
/// superseded history (#632, PR #671 F2). A present-but-empty set is a
/// legitimate answer (the namespace has no active generation) and is accepted.
fn pinned_generations_from_daemon_list(
    namespace: &str,
    reply: &serde_json::Value,
) -> anyhow::Result<std::collections::HashSet<u64>> {
    let field = reply.get("active_generations").ok_or_else(|| {
        anyhow::anyhow!(
            "daemon /cli/read list reply for '{namespace}' is missing 'active_generations'; \
             refusing to treat unpinned rows as live (stale daemon?)"
        )
    })?;
    serde_json::from_value(field.clone()).map_err(|e| {
        anyhow::anyhow!(
            "daemon /cli/read list reply for '{namespace}' has malformed \
             'active_generations': {e}"
        )
    })
}

#[cfg(test)]
mod runtime_tests {
    use lbug::{Connection, Database, PreparedStatement, SystemConfig};
    use std::cell::RefCell;
    use std::collections::{HashMap, HashSet};
    use std::sync::{Arc, Barrier};

    const THREADS: usize = 4;

    thread_local! {
        // One connection per thread and database, with each query prepared
        // once. Reusing the same prepared statement keeps the engine's
        // per-thread result-set allocation (keyed by statement descriptor)
        // stable instead of swapping in a fresh one for every query.
        static PER_THREAD: RefCell<HashMap<usize, ThreadDb>> = RefCell::new(HashMap::new());
    }

    struct ThreadDb {
        // Drop the prepared statements before the connection that owns them.
        statements: HashMap<String, PreparedStatement>,
        conn: Connection<'static>,
    }

    fn run(db: &Database, query: &str) -> Vec<Vec<lbug::Value>> {
        let conn = Connection::new(db).unwrap();
        let rows = conn.query(query).unwrap();
        rows.map(|row| row.unwrap()).collect()
    }

    fn run_prepared(db: &Arc<Database>, query: &str) -> Vec<Vec<lbug::Value>> {
        let key = Arc::as_ptr(db) as usize;
        PER_THREAD.with(|cell| {
            let mut dbs = cell.borrow_mut();
            let entry = dbs.entry(key).or_insert_with(|| {
                // The test database outlives every thread that reads it, so a
                // leaked strong reference gives its connection a 'static
                // lifetime for the thread-local.
                let leaked: &'static Arc<Database> = Box::leak(Box::new(Arc::clone(db)));
                let leaked: &'static Database = leaked;
                ThreadDb {
                    statements: HashMap::new(),
                    conn: Connection::new(leaked).unwrap(),
                }
            });
            if !entry.statements.contains_key(query) {
                let statement = entry.conn.prepare(query).unwrap();
                entry.statements.insert(query.to_string(), statement);
            }
            let statement = entry.statements.get_mut(query).unwrap();
            let rows = entry.conn.execute(statement, vec![]).unwrap();
            rows.map(|row| row.unwrap()).collect()
        })
    }

    fn pool_bytes(db: &Arc<Database>) -> u64 {
        let rows = run_prepared(db, "CALL bm_info() RETURN mem_usage");
        rows[0][0].to_string().parse().unwrap()
    }

    /// Reads every row, sorted, on `THREADS` blocking threads at once. The
    /// barrier keeps one thread from serving two of the reads.
    async fn read_on_all_threads(db: &Arc<Database>) -> HashSet<std::thread::ThreadId> {
        let barrier = Arc::new(Barrier::new(THREADS));
        let mut reads = tokio::task::JoinSet::new();
        for _ in 0..THREADS {
            let (db, barrier) = (db.clone(), barrier.clone());
            reads.spawn_blocking(move || {
                barrier.wait();
                let rows = run_prepared(&db, "MATCH (n:N) RETURN n.id, n.text ORDER BY n.id");
                assert_eq!(rows.len(), 1000);
                std::thread::current().id()
            });
        }
        reads.join_all().await.into_iter().collect()
    }

    /// The engine never drops the memory of a thread that has ended, so the
    /// runtime must reuse its blocking threads. The wait is longer than
    /// Tokio's default of ten seconds, after which it would start new ones.
    #[test]
    fn reads_after_an_idle_pause_reuse_threads_and_their_memory() {
        let dir = tempfile::tempdir().unwrap();
        let config = SystemConfig::default()
            .buffer_pool_size(64 * 1024 * 1024)
            .max_db_size(512 * 1024 * 1024);
        let db = Arc::new(Database::new(dir.path().join("db"), config).unwrap());
        run(
            &db,
            "CREATE NODE TABLE N(id INT64 PRIMARY KEY, text STRING)",
        );
        run(
            &db,
            "UNWIND range(1, 1000) AS i CREATE (:N {id: i, text: repeat('x', 1000)})",
        );
        run(&db, "CHECKPOINT");

        let runtime = super::runtime().unwrap();
        runtime.block_on(async {
            let threads = read_on_all_threads(&db).await;
            assert_eq!(threads.len(), THREADS);
            // Each thread reuses its prepared statement and result set, so a
            // live thread adds no pool memory across the pause; an expired
            // thread would allocate fresh result sets after the pause.
            let before = pool_bytes(&db);
            tokio::time::sleep(std::time::Duration::from_secs(12)).await;
            assert_eq!(read_on_all_threads(&db).await, threads);
            let after = pool_bytes(&db);
            assert!(
                after < before + 1024 * 1024,
                "the pool grew from {before} to {after} bytes"
            );
        });
    }
}

#[cfg(test)]
mod daemon_list_generation_tests {
    use super::pinned_generations_from_daemon_list;

    /// PR #671 F2: an absent or unparseable `active_generations` must be
    /// refused, not collapsed to an empty set that disables generation
    /// filtering. A present-but-empty set stays legitimate.
    #[test]
    fn daemon_list_generations_require_presence_and_parseability_not_emptiness() {
        let missing = serde_json::json!({ "rows": [] });
        let err = pinned_generations_from_daemon_list("ns", &missing)
            .expect_err("missing active_generations must be refused");
        assert!(err.to_string().contains("missing"), "{err}");

        let malformed = serde_json::json!({ "rows": [], "active_generations": ["4"] });
        let err = pinned_generations_from_daemon_list("ns", &malformed)
            .expect_err("malformed active_generations must be refused");
        assert!(err.to_string().contains("malformed"), "{err}");

        let empty = serde_json::json!({ "rows": [], "active_generations": [] });
        let got = pinned_generations_from_daemon_list("ns", &empty)
            .expect("a present-but-empty generation set is legitimate");
        assert!(got.is_empty());

        let pinned = serde_json::json!({ "rows": [], "active_generations": [3, 7] });
        let got = pinned_generations_from_daemon_list("ns", &pinned).unwrap();
        assert_eq!(got, std::collections::HashSet::from([3, 7]));
    }
}

fn print_learn_control(req: crate::learning::control::LearningControlRequest) {
    match crate::learning::control::apply_control(&req) {
        Ok(res) => match serde_json::to_string_pretty(&res) {
            Ok(out) => println!("{}", out),
            Err(e) => eprintln!("learn control result serialize failed: {}", e),
        },
        Err(e) => {
            eprintln!("learn control failed: {}", e);
            std::process::exit(1);
        }
    }
}

/// One async lock per normalized candidate version. Two `learn train`
/// commands whose versions differ only by whitespace target the same
/// directory; their artifact writes and promotion must not interleave.
static TRAIN_VERSION_LOCKS: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<String, std::sync::Arc<tokio::sync::Mutex<()>>>>,
> = std::sync::OnceLock::new();

fn train_lock_for(version: &str) -> std::sync::Arc<tokio::sync::Mutex<()>> {
    let map =
        TRAIN_VERSION_LOCKS.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    let mut map = map.lock().unwrap_or_else(|e| e.into_inner());
    map.entry(version.to_string())
        .or_insert_with(|| std::sync::Arc::new(tokio::sync::Mutex::new(())))
        .clone()
}

fn ensure_learn_train_not_paused(root: &std::path::Path) -> anyhow::Result<()> {
    let status = crate::learning::control::load_status(root);
    if status.pending_reason.as_deref() == Some("paused") {
        return Err(anyhow::anyhow!(
            "learn train paused: training refused while learning control is paused at {}; resume to continue",
            root.display()
        ));
    }
    Ok(())
}

fn mirror_candidate_bundle_to_serving(
    candidate_dir: &std::path::Path,
    serve_dir: &std::path::Path,
) -> anyhow::Result<()> {
    std::fs::create_dir_all(serve_dir)?;
    for fname in [
        "model.onnx",
        "manifest.json",
        "calibration.json",
        "tokenizer.json",
    ] {
        let src = candidate_dir.join(fname);
        let dst = serve_dir.join(fname);
        std::fs::copy(&src, &dst).map_err(|e| {
            anyhow::anyhow!(
                "failed to copy {} from {} to serving location {}: {}",
                fname,
                src.display(),
                dst.display(),
                e
            )
        })?;
    }
    Ok(())
}

/// Build the dedup dataset, train a candidate, evaluate it fail-closed, and
/// promote it when the real eval report carries numeric metrics.
async fn run_learn_train(version: &str) -> anyhow::Result<()> {
    let root = crate::learning::control::default_learning_dir();
    ensure_learn_train_not_paused(&root)?;

    // Normalize once at the boundary: the serving provider trims the manifest
    // identity and promotion persists this exact string for the gating
    // exact-match, so all three must see the same normalized version.
    let version = crate::learning::trainer::normalize_version(version);
    if version.is_empty() {
        return Err(anyhow::anyhow!(
            "learn train requires a non-blank version; refusing before writing any candidate artifacts"
        ));
    }
    let version_lock = train_lock_for(&version);
    let _version_guard = version_lock.lock().await;
    let paths = crate::judgment::laya_onnx::LearningPaths::new(root.clone());
    let mgr = crate::judgment::laya_onnx::LearningRuntimeManager::new(paths.clone());
    let rt_state = mgr.ensure_ready().await;
    let runtime = std::sync::Arc::new(mgr.runtime()?);
    let trainer = crate::learning::trainer::Trainer::new(runtime);

    let mut job_state = trainer.transition(
        &crate::learning::trainer::TrainingJobState::WaitingForData,
        crate::learning::trainer::TrainingJobState::Training,
    )?;

    let policy = crate::learning::dataset::DistancePolicy::load_from(&paths.root_dir());
    policy.save_to(&paths.root_dir())?;
    // Thread 9: version-specific dataset dir so concurrent trainings for
    // different versions do not overwrite shared `root/dataset` files.
    let versioned_dataset_dir = paths.root_dir().join("dataset").join(&version);
    let dataset_report =
        crate::learning::dataset::build_dedup_dataset(&paths.root_dir(), &versioned_dataset_dir)
            .await?;

    trainer.train_candidate(&version).await?;
    job_state = trainer.transition(
        &job_state,
        crate::learning::trainer::TrainingJobState::ProxyShadow,
    )?;

    // The builtin train path writes under `<root>/.cache/laya/candidates/<version>`.
    let candidate_dir = paths.candidate_dir(&version)?;
    let eval_path = candidate_dir.join("eval_report.json");
    let eval_raw = std::fs::read_to_string(&eval_path).map_err(|_| {
        anyhow::anyhow!(
            "no eval_report.json for candidate {} at {}; training did not produce a measurable artifact; evaluation refused (fail-closed)",
            version,
            eval_path.display()
        )
    })?;
    let eval_report: crate::learning::trainer::EvaluationReport = serde_json::from_str(&eval_raw)
        .map_err(|e| {
        anyhow::anyhow!("eval_report.json for {} is not parseable: {}", version, e)
    })?;
    let score = trainer.evaluate_candidate(&eval_report)?;
    job_state = trainer.transition(
        &job_state,
        crate::learning::trainer::TrainingJobState::GoldShadow,
    )?;

    let bundle = crate::learning::model_bundle::ModelBundle::load(&candidate_dir, "laya")?;

    // A report score alone cannot qualify promotion: both the evaluated
    // candidate and the bundle that will be served must be the requested one.
    crate::learning::trainer::assert_candidate_identity(&version, &eval_report, &bundle.version)?;

    // Refuse zero-data synthetic promotion: require real training rows,
    // DatasetCalibrated tier, and a held-out evaluation partition.
    let train_rows = dataset_report.train_rows;
    let manifest_text =
        std::fs::read_to_string(candidate_dir.join("manifest.json")).map_err(|e| {
            anyhow::anyhow!("Cannot read bundle manifest for calibration_tier check: {e}")
        })?;
    let manifest_val: serde_json::Value = serde_json::from_str(&manifest_text)
        .map_err(|e| anyhow::anyhow!("Bad bundle manifest JSON: {e}"))?;
    let calibration_tier = manifest_val
        .get("calibration_tier")
        .and_then(|v| v.as_str())
        .unwrap_or("ProxyInternal");
    let held_out_eval_exists = eval_report.suites.iter().any(|s| s.name == "dataset_eval");
    if train_rows == 0 || calibration_tier != "DatasetCalibrated" || !held_out_eval_exists {
        return Err(anyhow::anyhow!(
            "promotion refused: zero-data synthetic candidate (train_rows={}, calibration_tier={}, held_out_eval={})",
            train_rows,
            calibration_tier,
            held_out_eval_exists
        ));
    }

    // Serialize the manifest read-modify-write with `learn control rollback`.
    let manifest_lock = crate::learning::trainer::active_manifest_lock(&paths.root_dir());
    let _manifest_guard = manifest_lock.lock().unwrap_or_else(|e| e.into_inner());

    // Promote in the active manifest and persist it.
    let manifest_path = paths.root_dir().join("active_manifest.json");
    let mut manifest = crate::learning::control::load_manifest(&paths.root_dir());
    trainer.promote(&mut manifest, &version, score)?;
    job_state = trainer.transition(
        &job_state,
        crate::learning::trainer::TrainingJobState::Promoted,
    )?;

    std::fs::create_dir_all(paths.root_dir())?;
    std::fs::write(&manifest_path, serde_json::to_string_pretty(&manifest)?)?;

    // Mirror promoted versions into status.json.
    let mut status = crate::learning::control::load_status(&paths.root_dir());
    status.active_version = manifest.active_version.clone();
    status.previous_good_version = manifest.previous_good_version.clone();
    status.candidate_version = None;
    status.training_state = job_state;
    status.runtime_state = match rt_state {
        crate::judgment::laya_onnx::LayaReadiness::Ready => {
            crate::judgment::laya_onnx::RuntimeState::Ready
        }
        crate::judgment::laya_onnx::LayaReadiness::Degraded { .. } => {
            crate::judgment::laya_onnx::RuntimeState::Unavailable
        }
    };
    status.latest_evaluation = Some(eval_report);
    std::fs::write(
        paths.root_dir().join("status.json"),
        serde_json::to_string_pretty(&status)?,
    )?;

    // Mirror promoted bundle to serving location so `learn train` (and serving) loads the correct bundle.
    // Copy all 4 bundle files (model.onnx, manifest.json, calibration.json, tokenizer.json) with error propagation.
    let serve_dir = paths.root_dir().join("artifacts").join("laya-bundle");
    mirror_candidate_bundle_to_serving(&candidate_dir, &serve_dir)?;

    println!(
        "{}",
        serde_json::json!({
            "ok": true,
            "version": version.clone(),
            "rt_state": format!("{:?}", rt_state),
            "score": score,
            "active_version": manifest.active_version,
            "previous_good_version": manifest.previous_good_version,
            "checkpoint_path": bundle.checkpoint_path(),
            "manifest_path": bundle.manifest_path(),
            "dataset_report": dataset_report,
            "train_jsonl": paths.train_jsonl(),
            "proxy_eval_jsonl": paths.proxy_eval_jsonl(),
            "base_model_dir": paths.base_model_dir(),
            "candidate_dir": paths.candidate_dir(&version).map(|p| p.to_string_lossy().to_string()).unwrap_or_else(|e| format!("ERROR: {e}")),
        })
    );
    Ok(())
}

async fn run_migrate_taxonomy_ids(
    store: Arc<dyn crate::traits::VectorStore>,
    scope: Option<&str>,
    dry_run: bool,
) -> anyhow::Result<()> {
    let ls = crate::traits::VectorStore::as_any(&*store)
        .downcast_ref::<crate::store::ladybug::LadybugStore>()
        .ok_or_else(|| {
            anyhow::anyhow!("migrate-taxonomy-ids requires the local LadybugDB store")
        })?;

    let mut namespaces = ls.list_namespaces().await?;
    namespaces.sort();
    if let Some(want) = scope {
        if !namespaces.iter().any(|n| n.eq_ignore_ascii_case(want)) {
            anyhow::bail!(
                "no namespace '{}' here; known: {:?}. Refusing unscoped migration.",
                want,
                namespaces
            );
        }
        namespaces.retain(|n| n.eq_ignore_ascii_case(want));
    }

    let mut summary = crate::rdf::taxonomy::LegacyTaxonomyMigrationSummary::default();
    for ns in &namespaces {
        let report = crate::rdf::taxonomy::migrate_legacy_taxonomy_row_ids(ls, ns, dry_run)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;
        summary.scanned += report.scanned;
        summary.migrated += report.migrated;
        summary.skipped += report.skipped;
        summary.conflicts += report.conflicts;
        summary.failed += report.failed;
        println!(
            "namespace={} scanned={} migrated={} skipped={} conflicts={} failed={}{}",
            report.namespace,
            report.scanned,
            report.migrated,
            report.skipped,
            report.conflicts,
            report.failed,
            if dry_run { " (dry-run)" } else { "" }
        );
        for detail in &report.details {
            println!("  - {}", flatten_detail_for_display(detail));
        }
        summary.namespaces.push(report);
    }
    println!(
        "TOTAL scanned={} migrated={} skipped={} conflicts={} failed={}",
        summary.scanned, summary.migrated, summary.skipped, summary.conflicts, summary.failed
    );
    // F0456: pure read/census conflicts are reported but do not make a
    // read-only/partial run exit non-zero; only hard write/runtime failures do.
    match migrate_taxonomy_outcome(&summary) {
        Err(msg) => anyhow::bail!("{msg}"),
        Ok(Some(msg)) => eprintln!("{msg}"),
        Ok(None) => {}
    }
    Ok(())
}

/// F0451: report details may contain raw ids/errors. Flatten every character
/// that could break a single-line terminal/log record -- control characters
/// plus the Unicode line and paragraph separators -- before printing.
fn flatten_detail_for_display(detail: &str) -> String {
    detail
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') {
                ' '
            } else {
                c
            }
        })
        .collect()
}

/// F0456: exit policy for `migrate-taxonomy-ids`. Pure conflicts are reported
/// on stderr and exit zero; any hard failure exits nonzero.
fn migrate_taxonomy_outcome(
    summary: &crate::rdf::taxonomy::LegacyTaxonomyMigrationSummary,
) -> Result<Option<&'static str>, &'static str> {
    if summary.failed > 0 {
        Err("taxonomy id migration completed with failures")
    } else if summary.conflicts > 0 {
        Ok(Some(
            "taxonomy id migration completed with conflicts (review details above); no hard failures",
        ))
    } else {
        Ok(None)
    }
}

/// The doctor's pinned-list gate: `None` means the namespace is skipped and
/// the reason already reported (fail-closed), `Some` means its rows may be
/// classified. Extracted so the call site's policy is testable without HTTP.
fn doctor_pin_outcome<T>(ns: &str, loaded: anyhow::Result<T>) -> Option<T> {
    match loaded {
        Ok(pair) => Some(pair),
        Err(e) => {
            eprintln!("doctor skipped '{ns}': cannot list/pin live generation set: {e}");
            None
        }
    }
}

/// One namespace's doctor findings, rendered on its own so the report can be
/// golden-checked without the CLI or a stdout capture (P3-5).
struct DoctorNamespaceReport<'a> {
    ns: &'a str,
    memories: usize,
    ingested: usize,
    unqualified: &'a [String],
    raw_declared: &'a [String],
    missing: &'a [String],
    never_read: usize,
    enrichment: &'a [(String, String)],
}

fn render_doctor_namespace(report: &DoctorNamespaceReport<'_>) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    let _ = writeln!(out, "[{}] {} memories", report.ns, report.memories);
    let _ = writeln!(
        out,
        "  [{}] ingested nodes carrying this namespace in their id: {} of {}",
        report.ns,
        report.ingested - report.unqualified.len(),
        report.ingested
    );
    if !report.unqualified.is_empty() {
        let _ = writeln!(
            out,
            "    {} predate namespace qualification. They resolve, but the next",
            report.unqualified.len()
        );
        let _ = writeln!(out, "    project ingesting a shared path takes them.");
        for id in report.unqualified.iter().take(3) {
            let _ = writeln!(out, "      {id}");
        }
        let _ = writeln!(
            out,
            "    Migrate: neurostrata-mcp ingest <dir> {}",
            report.ns
        );
        let _ = writeln!(out, "    Backup first: re-ingest rewrites every id.");
    }
    let _ = writeln!(
        out,
        "  [{}] declared targets that need the older absolute form resolved: {}",
        report.ns,
        report.raw_declared.len()
    );
    for target in report.raw_declared.iter().take(3) {
        let _ = writeln!(out, "    {target}");
    }
    let _ = writeln!(
        out,
        "  [{}] declared targets that match nothing ingested: {}",
        report.ns,
        report.missing.len()
    );
    for target in report.missing.iter().take(3) {
        let _ = writeln!(out, "    {target}");
    }
    let _ = writeln!(
        out,
        "  [{}] memories never counted as read: {} of {}",
        report.ns, report.never_read, report.memories
    );
    if report.never_read == report.memories && report.memories > 0 {
        let _ = writeln!(
            out,
            "    Every one. Before the embedding decode was fixed, each retrieval tried to"
        );
        let _ = writeln!(
            out,
            "    write an empty vector and was refused, so the Neural Gain Filter had nothing"
        );
        let _ = writeln!(
            out,
            "    to rank by. Counts start rising again from the next search."
        );
    }
    for (key, value) in report.enrichment {
        let _ = writeln!(out, "  [{}] {}: {}", report.ns, key, value);
    }
    let _ = writeln!(out);
    out
}

async fn run_doctor(read: &ReadSource, scope: Option<&str>) -> anyhow::Result<()> {
    // Read-only by design: it names what an upgrade left
    // behind and how to fix it, and touches nothing itself.
    // Guinea-pig BUG-9: every result is scoped and labeled.
    // Unscoped output is what produced a confident wrong
    // answer about a different project's graph.
    let mut namespaces = read.namespaces().await?;
    namespaces.sort();
    if let Some(want) = scope {
        if !namespaces.iter().any(|n| n.eq_ignore_ascii_case(want)) {
            anyhow::bail!(
                "no namespace '{}' here; known: {:?}. Refusing to print unscoped results.",
                want,
                namespaces
            );
        }
        namespaces.retain(|n| n.eq_ignore_ascii_case(want));
        println!("Namespace: {:?}\n", namespaces);
    } else {
        println!("Namespaces (all): {:?}\n", namespaces);
    }

    let mut collisions = 0;
    for (i, a) in namespaces.iter().enumerate() {
        for b in namespaces.iter().skip(i + 1) {
            if a.eq_ignore_ascii_case(b) {
                collisions += 1;
                let a_len = match read.list(a).await {
                    Ok(m) => m.len(),
                    Err(e) => {
                        tracing::warn!("doctor list failed for '{a}': {e}");
                        0
                    }
                };
                let b_len = match read.list(b).await {
                    Ok(m) => m.len(),
                    Err(e) => {
                        tracing::warn!("doctor list failed for '{b}': {e}");
                        0
                    }
                };
                println!("Two spellings of one project:");
                println!("  '{}' holds {} memories", a, a_len);
                println!("  '{}' holds {} memories", b, b_len);
                let (from, to) = if a_len < b_len { (a, b) } else { (b, a) };
                println!(
                    "  Merge with: neurostrata-mcp move '{}' <id> '{}'  (one per id)\n",
                    from, to
                );
            }
        }
    }
    if collisions == 0 {
        println!("No namespaces differ only by case.\n");
    }

    let mut skipped = 0usize;
    for ns in &namespaces {
        // Pinning needs the live generation set. If it cannot be read (or a
        // stale daemon does not send it), skip this namespace rather than
        // classifying unpinned and counting superseded history as live -- the
        // same fail-closed choice the snapshot doctor makes (#632, #671 F2).
        let loaded = read.list_with_active_generations(ns).await;
        let Some((memories, active_generations)) = doctor_pin_outcome(ns, loaded) else {
            skipped += 1;
            continue;
        };
        let targets = crate::diagnostic::classify::classify_normalizable_namespace_targets(
            ns,
            &memories,
            &active_generations,
        );
        let raw_declared = targets.raw_declared_targets;
        let missing = targets.orphaned_targets;
        let mut never_read = 0;
        let mut ingested = 0;
        let mut unqualified = Vec::new();
        let mut enrichment: Vec<(String, String)> = Vec::new();

        for memory in &memories {
            // Ingested ids carry the namespace that owns them.
            // One written before that changed does not, and a
            // bare path is unique to a project rather than to
            // the database -- so two projects holding the same
            // path still collide until each is re-ingested.
            if memory.payload.user_id == "auto-ingestor" {
                ingested += 1;
                if !crate::parser::ingest::is_qualified(ns, &memory.id) {
                    unqualified.push(memory.id.clone());
                }
            }

            if memory
                .payload
                .metadata
                .get("access_count")
                .and_then(|v| v.as_i64())
                .unwrap_or(0)
                == 0
            {
                never_read += 1;
            }
            // F11: collect enrichment_state and ontology_warnings from a
            // registry row in this same pass, never a second walk.
            if crate::registry::is_registry_row(&memory.payload.metadata) {
                if let Some(es) = memory.payload.metadata.get("enrichment_state") {
                    enrichment.push(("enrichment_state".to_string(), es.to_string()));
                }
                if let Some(ow) = memory.payload.metadata.get("ontology_warnings") {
                    enrichment.push(("ontology_warnings".to_string(), ow.to_string()));
                }
            }
        }

        print!(
            "{}",
            render_doctor_namespace(&DoctorNamespaceReport {
                ns,
                memories: memories.len(),
                ingested,
                unqualified: &unqualified,
                raw_declared: &raw_declared,
                missing: &missing,
                never_read,
                enrichment: &enrichment,
            })
        );
    }

    if skipped > 0 {
        eprintln!("doctor: skipped {skipped} namespace(s); results are incomplete.");
    }
    doctor_outcome(namespaces.len(), skipped)
}

/// The doctor's exit outcome. A run where every namespace was skipped
/// classified nothing: printing a warning and returning success would let a
/// script treat an empty report as a clean bill of health (N-D1).
fn doctor_outcome(namespaces: usize, skipped: usize) -> anyhow::Result<()> {
    if namespaces > 0 && skipped == namespaces {
        anyhow::bail!("doctor: every namespace was skipped; nothing could be classified");
    }
    Ok(())
}

async fn run_namespaces(read: &ReadSource) -> anyhow::Result<()> {
    let namespaces = read.namespaces().await?;
    println!("Namespaces:");
    for ns in namespaces {
        println!("  - {}", ns);
    }

    Ok(())
}

async fn run_list(read: &ReadSource, namespace: &str) -> anyhow::Result<()> {
    // A plain listing is unpinned by construction: superseded history may be
    // among the rows, which is why it is only used for display and counts.
    let results = read.list(namespace).await?.into_rows();
    println!(
        "Found {} memories in namespace '{}':\n",
        results.len(),
        namespace
    );
    for res in results {
        let location_str = if res.payload.location.is_empty() {
            "N/A".to_string()
        } else {
            res.payload.location.clone()
        };
        println!("--- ID: {} ---", res.id);
        println!("Type: {}", res.payload.memory_type);
        println!("Location: {}", location_str);
        println!("Content: {}\n", res.payload.content);
    }

    Ok(())
}

#[cfg(test)]
#[allow(clippy::await_holding_lock)]
mod tests {
    use super::*;

    #[test]
    fn learn_train_pause_guard_refuses_paused_and_allows_resumed() {
        use crate::learning::control::{
            LearningControlAction, LearningControlRequest, apply_control_at,
        };
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        assert!(ensure_learn_train_not_paused(root).is_ok());

        let pause = LearningControlRequest {
            action: LearningControlAction::Pause,
            purge_observations: false,
        };
        apply_control_at(root, &pause).expect("pause control");
        let err = ensure_learn_train_not_paused(root)
            .expect_err("paused learning control must refuse train");
        assert!(err.to_string().contains("paused"), "{err}");

        let resume = LearningControlRequest {
            action: LearningControlAction::Resume,
            purge_observations: false,
        };
        apply_control_at(root, &resume).expect("resume control");
        ensure_learn_train_not_paused(root).expect("resumed learning control must allow train");
    }

    #[test]
    fn mirror_candidate_bundle_copies_all_four_files_and_errors_when_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let paths = crate::judgment::laya_onnx::LearningPaths::new(root.to_path_buf());
        let version = "v9.0.0".to_string();
        let candidate_dir = paths.candidate_dir(&version).expect("candidate dir");
        assert_eq!(
            candidate_dir,
            root.join(".cache")
                .join("laya")
                .join("candidates")
                .join(&version)
        );
        std::fs::create_dir_all(&candidate_dir).unwrap();
        let names = [
            "model.onnx",
            "manifest.json",
            "calibration.json",
            "tokenizer.json",
        ];
        for name in names {
            std::fs::write(candidate_dir.join(name), format!("bytes-of-{name}")).unwrap();
        }
        let serve_dir = root.join("artifacts").join("laya-bundle");
        mirror_candidate_bundle_to_serving(&candidate_dir, &serve_dir).unwrap();
        for name in names {
            assert_eq!(
                std::fs::read_to_string(serve_dir.join(name)).unwrap(),
                format!("bytes-of-{name}")
            );
        }

        std::fs::remove_file(candidate_dir.join("tokenizer.json")).unwrap();
        let err = mirror_candidate_bundle_to_serving(&candidate_dir, &serve_dir)
            .expect_err("missing bundle file must propagate an error");
        assert!(err.to_string().contains("tokenizer.json"), "{err}");
    }

    #[test]
    fn task_gate_looks_for_the_manifest_at_the_repo_root_only_with_rev() {
        let cwd = std::path::Path::new("/repo/src");
        let top = Some(std::path::PathBuf::from("/repo"));
        assert_eq!(
            doc_gate_root(true, cwd, top.clone()),
            std::path::PathBuf::from("/repo"),
            "with --rev a nested folder still finds the repository's manifest"
        );
        assert_eq!(
            doc_gate_root(false, cwd, top),
            cwd.to_path_buf(),
            "without --rev the gate looks where it runs, as before"
        );
        assert_eq!(doc_gate_root(true, cwd, None), cwd.to_path_buf());
    }

    #[test]
    fn whitespace_equivalent_versions_share_one_train_lock() {
        let normalized = |raw: &str| crate::learning::trainer::normalize_version(raw);
        let first = train_lock_for(&normalized("  v1  "));
        let second = train_lock_for(&normalized("v1"));
        let other = train_lock_for(&normalized("v2"));
        assert!(Arc::ptr_eq(&first, &second));
        assert!(!Arc::ptr_eq(&first, &other));
    }

    #[test]
    fn fallback_read_only_command_census_is_explicit() {
        assert!(fallback_read_only_command(&Commands::Namespaces));
        assert!(fallback_read_only_command(&Commands::Doctor {
            namespace: None
        }));
        assert!(fallback_read_only_command(&Commands::List {
            namespace: "NeuroStrata".to_string()
        }));
        // A command that writes must still be allowed to open (and create)
        // the store; only read/report arms take the #390 guard.
        assert!(!fallback_read_only_command(&Commands::Status));
    }

    /// F0451: a report detail is flattened to one display line: control
    /// characters and U+2028/U+2029 line/paragraph separators become spaces.
    #[test]
    fn migrate_taxonomy_detail_display_flattens_line_separators() {
        assert_eq!(
            flatten_detail_for_display("a\u{2028}b\u{2029}c\nd\re\tf"),
            "a b c d e f"
        );
        assert_eq!(flatten_detail_for_display("plain detail"), "plain detail");
    }

    /// F0456: a pure conflict is reported, not a nonzero exit; any hard
    /// failure dominates and exits nonzero.
    #[test]
    fn migrate_taxonomy_outcome_reports_conflicts_without_failing() {
        use crate::rdf::taxonomy::LegacyTaxonomyMigrationSummary;
        let summary = |conflicts, failed| LegacyTaxonomyMigrationSummary {
            conflicts,
            failed,
            ..Default::default()
        };
        assert_eq!(migrate_taxonomy_outcome(&summary(0, 0)), Ok(None));
        assert_eq!(
            migrate_taxonomy_outcome(&summary(2, 0)),
            Ok(Some(
                "taxonomy id migration completed with conflicts (review details above); no hard failures"
            ))
        );
        assert_eq!(
            migrate_taxonomy_outcome(&summary(0, 1)),
            Err("taxonomy id migration completed with failures")
        );
        assert_eq!(
            migrate_taxonomy_outcome(&summary(2, 1)),
            Err("taxonomy id migration completed with failures")
        );
    }

    /// F0456: a real read-only conflict run (duplicate legacy rows competing
    /// for one canonical id) returns Ok from the CLI entry point instead of
    /// bailing, leaving both rows untouched for review.
    #[tokio::test]
    async fn run_migrate_taxonomy_ids_succeeds_on_a_pure_conflict() {
        use crate::traits::VectorStore as _;
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = crate::store::ladybug::LadybugStore::for_testing(tmp.path().join("db"), 4)
            .expect("store");
        let ns = "team.proj";
        store.init(ns).await.expect("init");
        for id in ["thesis-team~2eproj--v1", "thesis-v1"] {
            let metadata = serde_json::json!({"thesis_version": 1, "valid_from": 0});
            let query = format!(
                "CREATE (:Memory {{id: '{}', namespace: '{}', content: 'seeded thesis', user_id: 'alice', memory_type: 'thesis', agent_name: '', location: '', location_lines: '', metadata: '{}'}})",
                crate::store::ladybug::escape_ladybug_string(id),
                crate::store::ladybug::escape_ladybug_string(ns),
                crate::store::ladybug::escape_ladybug_string(&metadata.to_string()),
            );
            store
                .with_conn(move |conn| {
                    conn.query(&query)?;
                    Ok(())
                })
                .await
                .expect("seed the legacy thesis row");
        }
        run_migrate_taxonomy_ids(Arc::new(store), Some(ns), false)
            .await
            .expect("pure conflicts are reported, not fatal");
    }

    /// The dry-run arm must refuse a reserved destination before it reads any
    /// directory. The path below deliberately does not exist: with the guard
    /// after the walk, `dry_run_directory` would treat the missing root as an
    /// empty tree and return a report instead of the reserved-destination
    /// error (issue #417).
    #[tokio::test]
    async fn cli_ingest_dry_run_refuses_reserved_destination_before_reading_the_tree() {
        let missing = std::env::temp_dir().join(format!(
            "ns-dry-run-reserved-missing-{}",
            uuid::Uuid::new_v4()
        ));
        let missing_str = missing.to_str().expect("utf-8 path");

        // Inject the tree walk so an actual probe is observable: the missing
        // directory alone would stay missing even if the walk ran first.
        let probed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let probe_flag = probed.clone();
        let error = run_ingest_dry_run_with(
            "  __NEUROSTRATA_INGEST_STAGE__probe ",
            missing_str,
            None,
            "estimate",
            move |_, _, _| {
                probe_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                async { Ok(String::new()) }
            },
        )
        .await
        .expect_err("a reserved destination is refused");

        assert!(
            error
                .to_string()
                .contains("ingest destination uses the reserved internal staging namespace"),
            "the refusal names the reserved staging namespace: {error}"
        );
        assert!(
            !probed.load(std::sync::atomic::Ordering::SeqCst),
            "the refusal must happen before the dry-run tree walk is invoked"
        );
        assert!(
            !missing.exists(),
            "the refusal happens before the dry-run walk touches the tree"
        );
    }

    /// The `action` and `scenario` examples in the CLI reference parse as
    /// written: optional `[...]` parts left out, each `<placeholder>` one
    /// word. A changed argument order breaks this test, not the reader.
    #[test]
    fn the_cli_reference_action_and_scenario_examples_parse() {
        let doc = include_str!("../docs/features-api/cli-reference.md");
        // One word (`1`) per `<placeholder>`; optional `[...]` parts left out, or
        // kept so a renamed flag fails too.
        let argv = |line: &str, optional: bool| {
            let (mut out, mut depth, mut placeholder) = (String::new(), 0, false);
            for c in line.chars() {
                match c {
                    '[' => depth += 1,
                    ']' => depth -= 1,
                    _ if depth > 0 && !optional => {}
                    '<' => {
                        placeholder = true;
                        // A digit reads as a number and as text.
                        out.push('1');
                    }
                    '>' => placeholder = false,
                    '\'' => {}
                    _ if placeholder => {}
                    _ => out.push(c),
                }
            }
            out
        };
        let mut checked = 0;
        for line in doc.lines() {
            let line = line.split("  #").next().unwrap_or_default().trim();
            let ours = line.starts_with("neurostrata-mcp action ")
                || line.starts_with("neurostrata-mcp scenario ");
            if !ours || line.ends_with('\\') {
                continue;
            }
            for optional in [false, true] {
                let words = argv(line, optional);
                let words: Vec<&str> = words.split_whitespace().collect();
                if let Err(e) = Cli::try_parse_from(&words) {
                    panic!("{line} (optional parts: {optional})\n{e}");
                }
            }
            checked += 1;
        }
        assert!(checked >= 12, "only {checked} examples found");
    }

    #[test]
    fn fallback_read_only_command_splits_insights_taxonomy_and_export_variants() {
        let parsed = |argv: &[&str]| -> Commands {
            let cli = Cli::try_parse_from(argv).expect("valid CLI surface");
            cli.command.expect("a command")
        };

        // Read arms: no store is minted, so a fresh install answers without
        // creating a bare ladybug.db (#390). export-graph only writes a file.
        for argv in [
            &["neurostrata-mcp", "insights", "ns"][..],
            &["neurostrata-mcp", "insights", "ns", "series"][..],
            &["neurostrata-mcp", "taxonomy", "tree", "ns"][..],
            &["neurostrata-mcp", "taxonomy", "briefing", "ns"][..],
            &[
                "neurostrata-mcp",
                "taxonomy",
                "compare",
                "ns",
                "--slugs",
                "a,b",
            ][..],
            &["neurostrata-mcp", "taxonomy", "gaps", "ns"][..],
            &["neurostrata-mcp", "taxonomy", "advise", "ns"][..],
            &["neurostrata-mcp", "export-graph"][..],
        ] {
            let cmd = parsed(argv);
            assert!(
                fallback_read_only_command(&cmd),
                "expected read-only fallback for {argv:?}"
            );
        }

        // Write arms must open (and, on a fresh path, create) the store so the
        // mutation is applied. A false "read" answer claims success without
        // doing the work.
        for argv in [
            &["neurostrata-mcp", "insights", "ns", "define"][..],
            &["neurostrata-mcp", "insights", "ns", "remove"][..],
            &["neurostrata-mcp", "taxonomy", "set-thesis", "ns"][..],
            &["neurostrata-mcp", "taxonomy", "upsert-concept", "ns"][..],
        ] {
            let cmd = parsed(argv);
            assert!(
                !fallback_read_only_command(&cmd),
                "expected write fallback for {argv:?}"
            );
        }
    }

    #[test]
    fn fallback_read_only_command_includes_ontology_catalog_reads_only() {
        let parsed = |argv: &[&str]| -> Commands {
            let cli = Cli::try_parse_from(argv).expect("valid CLI surface");
            cli.command.expect("a command")
        };
        for argv in [
            &["neurostrata-mcp", "ontology-catalog", "status", "ns"][..],
            &["neurostrata-mcp", "ontology-catalog", "verify", "ns"][..],
            &["neurostrata-mcp", "ontology-catalog", "graphs", "ns"][..],
        ] {
            let cmd = parsed(argv);
            assert!(
                fallback_read_only_command(&cmd),
                "expected read-only fallback for {argv:?}"
            );
        }
        // Explicit project is the one catalog action that mutates: it must
        // open the store so the write is actually applied.
        assert!(!fallback_read_only_command(&parsed(&[
            "neurostrata-mcp",
            "ontology-catalog",
            "project",
            "ns"
        ])));
    }

    #[tokio::test]
    async fn ontology_catalog_status_verify_graphs_do_not_mint_ladybug_db() {
        let dir = tempfile::tempdir().expect("temp dir");
        let db = dir.path().join("ladybug.db");
        let parsed = |argv: &[&str]| -> Commands {
            let cli = Cli::try_parse_from(argv).expect("valid CLI surface");
            cli.command.expect("a command")
        };
        for argv in [
            &["neurostrata-mcp", "ontology-catalog", "status", "ns"][..],
            &["neurostrata-mcp", "ontology-catalog", "verify", "ns"][..],
            &["neurostrata-mcp", "ontology-catalog", "graphs", "ns"][..],
        ] {
            let cmd = parsed(argv);
            assert!(
                answers_without_opening_store(&db, &cmd),
                "a fresh path must answer {argv:?} without opening the store"
            );
            assert!(
                !store_path_present(&db),
                "no catalog read may mint a bare ladybug.db"
            );
        }
        assert!(
            !db.exists(),
            "the read fallback leaves the database path absent"
        );
        assert!(
            !answers_without_opening_store(
                &db,
                &parsed(&["neurostrata-mcp", "ontology-catalog", "project", "ns"])
            ),
            "project is a mutation: it must open (and may create) the store"
        );
    }

    #[tokio::test]
    async fn direct_report_on_absent_store_creates_no_store_file() {
        let root = std::env::temp_dir().join(format!("ns-gate-absent-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).expect("create fixture root");
        let db = root.join("ladybug.db");
        let config: Config = serde_json::from_value(serde_json::json!({
            "db_path": db.to_string_lossy()
        }))
        .expect("minimal config with only a db path");
        assert!(!store_path_present(&db));
        let report = direct_report(&config, "NeuroStrata", None)
            .await
            .expect("a fresh install has no tasks to judge");
        assert!(report.ok(), "an empty store yields a passing gate report");
        assert!(
            !store_path_present(&db),
            "#390: the metadata-only gate must not mint a bare store file"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A valid config with no database yet and no usable embedder: the CLI's
    /// direct root registry must NOT mint a bare store, which would void the
    /// pending setup-time model choice before it is ever offered (#390).
    #[tokio::test]
    async fn cli_root_registry_refuses_a_pristine_store_without_an_embedder() {
        let _model_env = crate::model_choice::model_env_test_lock().await;
        let _env = crate::daemon::project_root_env_test_lock();
        let _home = crate::rebac::tests::HomeGuard::empty();
        let _model = crate::rebac::tests::EnvGuard::unset("NEUROSTRATA_MODEL");
        let _key = crate::rebac::tests::EnvGuard::unset("NS_TEST_MISSING_KEY");
        let root =
            std::env::temp_dir().join(format!("ns-cli-root-registry-{}", uuid::Uuid::new_v4()));
        let config_dir = _home.home().join(".config").join("neurostrata");
        std::fs::create_dir_all(&config_dir).unwrap();
        // A remote model with no API key makes build_embedder fail fast; the
        // registry still needs only the configured dimensions.
        std::fs::write(
            config_dir.join("embedders.json"),
            r#"[{"model_name":"TestRemote","dimensions":4,"base_url":"http://127.0.0.1:1/mcp","api_key_env":"NS_TEST_MISSING_KEY"}]"#,
        )
        .unwrap();
        let db = root.join("db").join("ladybug.db");
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        _home.publish_config(&serde_json::json!({ "db_path": db.to_string_lossy() }).to_string());
        assert_eq!(
            crate::config::Config::default_path().unwrap(),
            config_dir.join("config.json"),
            "config resolution must read the isolated home"
        );
        _home.assert_isolated();
        let err = match open_cli_root_registry(DaemonProbe::Absent).await {
            Ok(_) => panic!("#390: a pristine store with no embedder must not be minted"),
            Err(e) => e,
        };
        assert!(
            err.contains("complete setup before writing root markers"),
            "{err}"
        );
        assert!(
            !store_path_present(&db),
            "#390: the refused open left no bare store file"
        );
    }

    /// `#212a`: the staging step creates its destination exclusively and
    /// refuses a symlink there rather than writing through it.
    #[cfg(unix)]
    #[test]
    fn stage_snapshot_member_refuses_a_symlinked_destination() {
        let root = std::env::temp_dir().join(format!("mcp-stage-symlink-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let from = root.join("member");
        std::fs::write(&from, b"store-bytes").unwrap();
        let victim = root.join("victim");
        std::fs::write(&victim, b"untouched").unwrap();
        let stage = root.join("member-0");
        std::os::unix::fs::symlink(&victim, &stage).unwrap();

        let err = stage_snapshot_member(&from, &stage)
            .expect_err("a symlinked stage destination is refused");
        assert!(
            err.to_string().contains("symlink"),
            "the refusal names the symlink: {err}"
        );
        assert_eq!(
            std::fs::read(&victim).unwrap(),
            b"untouched",
            "nothing is written through the rejected link"
        );
        assert!(
            std::fs::symlink_metadata(&stage)
                .unwrap()
                .file_type()
                .is_symlink(),
            "the refused entry is left in place, not unlinked"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Every entry in `parent` named like a staging directory for
    /// `target_name` (`.<name>.restore-*`).
    fn restore_stage_leftovers(
        parent: &std::path::Path,
        target_name: &str,
    ) -> Vec<std::path::PathBuf> {
        let prefix = format!(".{target_name}.restore-");
        std::fs::read_dir(parent)
            .map(|entries| {
                entries
                    .flatten()
                    .map(|entry| entry.path())
                    .filter(|path| {
                        path.file_name()
                            .map(|name| name.to_string_lossy().starts_with(&prefix))
                            .unwrap_or(false)
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// `#212a` review finding: a refused restore must not delete a foreign
    /// entry at a stage path. Staging now lives inside a private directory, so
    /// a link planted at the old sibling path is neither followed nor removed.
    #[cfg(unix)]
    #[test]
    fn restore_copy_leaves_a_foreign_stage_symlink_alone() {
        let root = std::env::temp_dir().join(format!("mcp-restore-foreign-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let snapshot = root.join("snapshot");
        std::fs::create_dir_all(&snapshot).unwrap();
        std::fs::write(snapshot.join("ladybug.store"), b"store-bytes").unwrap();
        // A directory where the WAL companion belongs fails the staging step.
        std::fs::create_dir_all(snapshot.join("ladybug.store.wal")).unwrap();

        let target = root.join("restored");
        let victim = root.join("victim");
        std::fs::write(&victim, b"untouched").unwrap();
        let foreign = root.join(format!(".restored.restore-{}-foreign", std::process::id()));
        std::os::unix::fs::symlink(&victim, &foreign).unwrap();

        let _ = copy_snapshot_into_place(&snapshot, &target)
            .expect_err("the WAL member is a directory");
        assert!(
            std::fs::symlink_metadata(&foreign)
                .unwrap()
                .file_type()
                .is_symlink(),
            "a foreign entry at the legacy stage path survives the failed restore"
        );
        assert_eq!(
            std::fs::read(&victim).unwrap(),
            b"untouched",
            "the foreign link's target is never written"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn copy_snapshot_into_place_is_failure_atomic_and_cleans_up_on_error() {
        // Issue #87: a companion copy that fails midway must not leave the
        // store file at the target — the restore is staged, committed only
        // as a whole set, and the staged files are removed on error.
        let root = std::env::temp_dir().join(format!("mcp-restore-atomic-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let snapshot = root.join("snapshot");
        std::fs::create_dir_all(&snapshot).unwrap();
        std::fs::write(snapshot.join("ladybug.store"), b"store-bytes").unwrap();
        // A directory where the WAL companion should be: fs::copy of it
        // fails, after the store file copy already succeeded.
        std::fs::create_dir_all(snapshot.join("ladybug.store.wal")).unwrap();

        let target = root.join("restored");
        let err = copy_snapshot_into_place(&snapshot, &target)
            .expect_err("copying a directory as the WAL companion fails");
        assert!(
            !target.exists(),
            "no partial store is left at the target after a failed companion copy: {err}"
        );
        let mut target_wal = target.as_os_str().to_os_string();
        target_wal.push(".wal");
        assert!(
            !std::path::Path::new(&target_wal).exists(),
            "no staged WAL survives a failed companion copy"
        );
        assert!(
            restore_stage_leftovers(&root, "restored").is_empty(),
            "the private staging directory is removed on failure"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn copy_snapshot_into_place_refuses_sidecar_directory_and_preserves_target_wal() {
        // Issue #95: a pre-existing target_wal file and a target_sidecar
        // directory must not leave a half-committed target. The sidecar
        // directory blocks the commit, so the call fails before target is
        // touched, the pre-existing WAL is preserved intact, and the target
        // file is absent.
        let root =
            std::env::temp_dir().join(format!("mcp-restore-sidecar-dir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let snapshot = root.join("snapshot");
        std::fs::create_dir_all(&snapshot).unwrap();
        std::fs::write(snapshot.join("ladybug.store"), b"store-bytes").unwrap();

        let target = root.join("restored");
        let target_wal = root.join("restored.wal");
        std::fs::write(&target_wal, b"preexisting-wal").unwrap();
        let target_sidecar = crate::model_choice::store_state_path(&target);
        std::fs::create_dir_all(&target_sidecar).unwrap();

        let err = copy_snapshot_into_place(&snapshot, &target)
            .expect_err("a directory at the sidecar path blocks the commit");
        assert!(
            !target.exists(),
            "the target store file must be absent when the sidecar path is a directory: {err}"
        );
        assert_eq!(
            std::fs::read(&target_wal).unwrap(),
            b"preexisting-wal",
            "the pre-existing target WAL must survive the refusal intact"
        );
        assert!(
            !root
                .join(format!("restored.restore-tmp-{}", std::process::id()))
                .exists(),
            "the staged store copy is removed on refusal"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// N-D1: a fully-skipped doctor run is an error, not a success.
    #[test]
    fn a_fully_skipped_doctor_run_is_an_error() {
        assert!(doctor_outcome(2, 2).is_err());
        assert!(doctor_outcome(2, 1).is_ok());
        assert!(doctor_outcome(0, 0).is_ok());
    }

    /// P2-8: the doctor's call site skips a namespace whose daemon reply does
    /// not carry the live generation set, and classifies a healthy one.
    #[test]
    fn a_daemon_reply_without_generations_skips_the_doctor_namespace() {
        let missing = serde_json::json!({ "rows": [] });
        assert!(
            doctor_pin_outcome("ns", pinned_generations_from_daemon_list("ns", &missing)).is_none(),
            "a reply without active_generations must skip, never classify unpinned"
        );

        let healthy = serde_json::json!({ "rows": [], "active_generations": [3] });
        let pinned = doctor_pin_outcome("ns", pinned_generations_from_daemon_list("ns", &healthy))
            .expect("a healthy reply is classified");
        assert_eq!(pinned, std::collections::HashSet::from([3]));
        let targets = crate::diagnostic::classify::classify_namespace_targets("ns", &[], &pinned);
        assert!(targets.raw_declared_targets.is_empty());
    }

    /// P3-5: the doctor report is rendered on its own, so its exact shape is
    /// golden-checked here instead of only existing on the CLI's stdout.
    #[test]
    fn the_doctor_namespace_report_is_stable() {
        let unqualified = vec!["bare-id".to_string()];
        let raw_declared = vec!["/raw/target".to_string()];
        let missing = vec!["/missing/target".to_string()];
        let enrichment = vec![("enrichment_state".to_string(), "complete".to_string())];
        let rendered = render_doctor_namespace(&DoctorNamespaceReport {
            ns: "ns",
            memories: 2,
            ingested: 2,
            unqualified: &unqualified,
            raw_declared: &raw_declared,
            missing: &missing,
            never_read: 2,
            enrichment: &enrichment,
        });
        let expected = "\
[ns] 2 memories
  [ns] ingested nodes carrying this namespace in their id: 1 of 2
    1 predate namespace qualification. They resolve, but the next
    project ingesting a shared path takes them.
      bare-id
    Migrate: neurostrata-mcp ingest <dir> ns
    Backup first: re-ingest rewrites every id.
  [ns] declared targets that need the older absolute form resolved: 1
    /raw/target
  [ns] declared targets that match nothing ingested: 1
    /missing/target
  [ns] memories never counted as read: 2 of 2
    Every one. Before the embedding decode was fixed, each retrieval tried to
    write an empty vector and was refused, so the Neural Gain Filter had nothing
    to rank by. Counts start rising again from the next search.
  [ns] enrichment_state: complete

";
        assert_eq!(rendered, expected);
    }

    /// P3-2: no entropy source fails closed; a predictable clock^pid nonce is
    /// never used for a stage directory name.
    #[test]
    fn a_restore_stage_nonce_fails_closed_without_entropy() {
        let err = restore_stage_nonce_with(|_| None).expect_err("no fallback nonce");
        assert!(err.to_string().contains("entropy"), "{err}");
        let nonce = restore_stage_nonce_with(|bytes| {
            bytes.copy_from_slice(&7u64.to_le_bytes());
            Some(())
        })
        .expect("a drawn nonce");
        assert_eq!(nonce, 7);
    }

    #[test]
    fn copy_snapshot_into_place_leaves_a_foreign_stage_directory_alone() {
        // A directory already sitting at a staging-shaped path is not ours
        // by construction: it carries no creator marker, so the sweep leaves
        // it (and its contents) exactly as found, and the restore simply uses
        // a different random stage name instead of being wedged by it (J-3,
        // J-4, J-5, J-7).
        let root =
            std::env::temp_dir().join(format!("mcp-restore-stage-dir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let snapshot = root.join("snapshot");
        std::fs::create_dir_all(&snapshot).unwrap();
        std::fs::write(snapshot.join("ladybug.store"), b"store-bytes").unwrap();

        let target = root.join("restored");
        let stage_dir = root.join(format!(".restored.restore-{}-planted", std::process::id()));
        std::fs::create_dir_all(&stage_dir).unwrap();
        let foreign = stage_dir.join("foreign.txt");
        std::fs::write(&foreign, b"not yours").unwrap();

        copy_snapshot_into_place(&snapshot, &target)
            .expect("a planted staging-shaped directory does not wedge the restore");
        assert_eq!(
            std::fs::read(&foreign).unwrap(),
            b"not yours",
            "the foreign file inside the planted directory survives untouched"
        );
        assert!(
            target.exists(),
            "the restore succeeds despite the planted directory"
        );
        assert!(
            restore_stage_leftovers(&root, "restored")
                .iter()
                .all(|path| path == &stage_dir),
            "the restore's own staging directory is cleaned up, the planted one remains"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn copy_snapshot_into_place_refuses_a_symlinked_stage_path() {
        // #212a review finding (Codex P1): a symlink at the staging
        // path is a pre-existing entry too. `Path::exists` follows the
        // link, so the old code passed the path to `remove_dir_all`;
        // the refusal must key on `symlink_metadata` and leave both
        // the link and its target alone.
        let root =
            std::env::temp_dir().join(format!("mcp-restore-stage-link-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let snapshot = root.join("snapshot");
        std::fs::create_dir_all(&snapshot).unwrap();
        std::fs::write(snapshot.join("ladybug.store"), b"store-bytes").unwrap();

        let target = root.join("restored");
        let victim = root.join("victim");
        std::fs::create_dir_all(&victim).unwrap();
        std::fs::write(victim.join("precious.txt"), b"untouched").unwrap();
        let stage_link = root.join(format!(".restored.restore-{}-planted", std::process::id()));
        std::os::unix::fs::symlink(&victim, &stage_link).unwrap();

        copy_snapshot_into_place(&snapshot, &target)
            .expect("a planted staging-shaped symlink does not wedge the restore");
        assert_eq!(
            std::fs::read(victim.join("precious.txt")).unwrap(),
            b"untouched",
            "nothing is deleted through the planted link"
        );
        assert!(
            std::fs::symlink_metadata(&stage_link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "the planted link is left in place, not unlinked"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn copy_snapshot_into_place_refuses_a_file_at_the_stage_path() {
        // #212a review finding (Codex P1): a regular file at the
        // staging path is refused with the same message, not passed
        // to a deletion attempt that fails with a misleading error.
        let root =
            std::env::temp_dir().join(format!("mcp-restore-stage-file-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let snapshot = root.join("snapshot");
        std::fs::create_dir_all(&snapshot).unwrap();
        std::fs::write(snapshot.join("ladybug.store"), b"store-bytes").unwrap();

        let target = root.join("restored");
        let stage_file = root.join(format!(".restored.restore-{}-planted", std::process::id()));
        std::fs::write(&stage_file, b"someone else's file").unwrap();

        copy_snapshot_into_place(&snapshot, &target)
            .expect("a planted staging-shaped file does not wedge the restore");
        assert_eq!(
            std::fs::read(&stage_file).unwrap(),
            b"someone else's file",
            "the planted file is left byte-identical"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn copy_snapshot_into_place_reclaims_a_dead_restores_stage_directory() {
        // A crashed restore leaves its staging directory behind with the
        // creator marker. A later restore must reclaim it (dead pid, our
        // marker, only our entry shapes) instead of accumulating leftovers or
        // refusing forever (J-3, J-5).
        let root = std::env::temp_dir().join(format!("mcp-restore-reclaim-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let snapshot = root.join("snapshot");
        std::fs::create_dir_all(&snapshot).unwrap();
        std::fs::write(snapshot.join("ladybug.store"), b"store-bytes").unwrap();

        let target = root.join("restored");
        // pid 0 is never a live userspace process, so /proc/0 is absent.
        let leftover = root.join(".restored.restore-0-deadbeef");
        std::fs::create_dir_all(&leftover).unwrap();
        std::fs::write(leftover.join("creator-pid"), b"0").unwrap();
        std::fs::write(leftover.join("member-0"), b"partial copy").unwrap();

        copy_snapshot_into_place(&snapshot, &target)
            .expect("a dead restore's leftover does not wedge the next restore");
        assert!(
            !leftover.exists(),
            "the dead restore's staging directory is reclaimed"
        );
        assert!(target.exists(), "the restore succeeds");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn dead_stage_reclaim_restores_the_only_copy_of_a_stashed_companion() {
        let root =
            std::env::temp_dir().join(format!("mcp-restore-reclaim-stash-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let stage = root.join(".restored.restore-0-deadbeef");
        std::fs::create_dir_all(&stage).unwrap();
        std::fs::write(stage.join("creator-pid"), b"0").unwrap();
        std::fs::write(stage.join("stash-0"), b"only-copy-wal").unwrap();

        let reclaimed = reclaim_dead_stage_dir(&stage).expect("reclaim should not error");
        assert!(
            reclaimed,
            "dead stage with sole-copy stash must be reclaimed"
        );
        assert!(!stage.exists(), "stage dir must be removed after recovery");
        let wal = {
            let mut os = root.join("restored").as_os_str().to_os_string();
            os.push(".wal");
            std::path::PathBuf::from(os)
        };
        assert_eq!(
            std::fs::read(&wal).unwrap(),
            b"only-copy-wal",
            "the only copy of the stashed companion must be restored to its dest"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn dead_stage_reclaim_refuses_when_companion_dest_is_occupied() {
        let root = std::env::temp_dir().join(format!(
            "mcp-restore-reclaim-stash-occupied-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let stage = root.join(".restored.restore-0-deadbeef");
        std::fs::create_dir_all(&stage).unwrap();
        std::fs::write(stage.join("creator-pid"), b"0").unwrap();
        std::fs::write(stage.join("stash-0"), b"only-copy-wal").unwrap();

        let wal = {
            let mut os = root.join("restored").as_os_str().to_os_string();
            os.push(".wal");
            std::path::PathBuf::from(os)
        };
        std::fs::write(&wal, b"newer-wal").unwrap();

        let reclaimed = reclaim_dead_stage_dir(&stage).expect("reclaim should not error");
        assert!(
            !reclaimed,
            "must not reclaim when a companion dest already exists"
        );
        assert!(stage.exists(), "stage dir must remain for manual recovery");
        assert_eq!(
            std::fs::read(stage.join("stash-0")).unwrap(),
            b"only-copy-wal",
            "stash bytes must remain intact"
        );
        assert_eq!(
            std::fs::read(&wal).unwrap(),
            b"newer-wal",
            "existing dest must not be overwritten"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn dead_stage_reclaim_refuses_an_unknown_stash_index() {
        let root = std::env::temp_dir().join(format!(
            "mcp-restore-reclaim-stash-badidx-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let stage = root.join(".restored.restore-0-deadbeef");
        std::fs::create_dir_all(&stage).unwrap();
        std::fs::write(stage.join("creator-pid"), b"0").unwrap();
        std::fs::write(stage.join("stash-99"), b"unknown").unwrap();

        let reclaimed = reclaim_dead_stage_dir(&stage).expect("reclaim should not error");
        assert!(
            !reclaimed,
            "must not reclaim when stash index is out of range"
        );
        assert!(stage.exists(), "stage dir must remain intact");
        assert_eq!(
            std::fs::read(stage.join("stash-99")).unwrap(),
            b"unknown",
            "unknown stash must not be deleted"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rollback_helper_removes_an_unchanged_installed_member() {
        let root =
            std::env::temp_dir().join(format!("mcp-restore-rollback-ours-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let stage = root.join("stage");
        std::fs::create_dir_all(&stage).unwrap();
        let dest = root.join("dest");
        std::fs::write(&dest, b"ours").unwrap();
        let meta = std::fs::symlink_metadata(&dest).unwrap();
        assert!(
            remove_installed_member_if_ours(&dest, Some(&meta), None, &stage, 0),
            "an unchanged installed member is ours to remove"
        );
        assert!(
            !dest.exists(),
            "unchanged installed member must be removed on rollback"
        );
        assert!(
            !stage.join("discard-0").exists(),
            "a verified member must not be left in quarantine"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rollback_helper_preserves_a_foreign_replacement() {
        let root = std::env::temp_dir().join(format!(
            "mcp-restore-rollback-foreign-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let installed = root.join("installed");
        std::fs::write(&installed, b"installed").unwrap();
        let meta = std::fs::symlink_metadata(&installed).unwrap();

        let stage = root.join("stage");
        std::fs::create_dir_all(&stage).unwrap();
        let dest = root.join("dest");
        std::fs::write(&dest, b"foreign").unwrap();
        // ensure dest is a different inode than the installed identity
        let dest_meta = std::fs::symlink_metadata(&dest).unwrap();
        assert!(
            !same_staged_identity(&meta, &dest_meta),
            "test setup must produce a different inode for the foreign replacement"
        );

        assert!(
            !remove_installed_member_if_ours(&dest, Some(&meta), None, &stage, 0),
            "a foreign replacement is not ours to remove"
        );
        assert_eq!(
            std::fs::read(&dest).unwrap(),
            b"foreign",
            "foreign replacement must be preserved byte-identical"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rollback_helper_treats_an_absent_dest_as_removed() {
        let root = std::env::temp_dir().join(format!(
            "mcp-restore-rollback-absent-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let stage = root.join("stage");
        std::fs::create_dir_all(&stage).unwrap();
        let identity = root.join("identity");
        std::fs::write(&identity, b"ours").unwrap();
        let meta = std::fs::symlink_metadata(&identity).unwrap();
        let missing = root.join("missing");
        assert!(
            remove_installed_member_if_ours(&missing, Some(&meta), None, &stage, 0),
            "an absent destination is already not ours"
        );
        assert!(!stage.join("discard-0").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rollback_helper_never_overwrites_an_earlier_quarantine() {
        let root = std::env::temp_dir().join(format!(
            "mcp-restore-rollback-discard-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let stage = root.join("stage");
        std::fs::create_dir_all(&stage).unwrap();
        let quarantined = stage.join("discard-0");
        std::fs::write(&quarantined, b"first-foreign").unwrap();
        let dest = root.join("dest");
        std::fs::write(&dest, b"installed-ours").unwrap();
        let meta = std::fs::symlink_metadata(&dest).unwrap();

        assert!(
            !remove_installed_member_if_ours(&dest, Some(&meta), None, &stage, 0),
            "an occupied quarantine slot must refuse the removal"
        );
        assert_eq!(
            std::fs::read(&quarantined).unwrap(),
            b"first-foreign",
            "the earlier quarantined foreign entry must never be overwritten"
        );
        assert_eq!(std::fs::read(&dest).unwrap(), b"installed-ours");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn restore_hooks_reach_the_commit_loop() {
        let root =
            std::env::temp_dir().join(format!("mcp-restore-hooks-reach-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let snapshot = root.join("snapshot");
        std::fs::create_dir_all(&snapshot).unwrap();
        std::fs::write(snapshot.join("ladybug.store"), b"store-bytes").unwrap();
        std::fs::write(snapshot.join("ladybug.store.wal"), b"wal-bytes").unwrap();
        let target = root.join("restored");

        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorder = seen.clone();
        restore_commit_hook::arm(&root, move |phase, index, _path| {
            recorder
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((phase.to_string(), index));
        });
        copy_snapshot_into_place(&snapshot, &target).expect("the restore should succeed");
        restore_commit_hook::disarm(&root);

        let seen = seen.lock().unwrap_or_else(|e| e.into_inner()).clone();
        for index in 0..2 {
            assert!(
                seen.contains(&("before_install".to_string(), index)),
                "the install hook must fire for member {index}: {seen:?}"
            );
            assert!(
                seen.contains(&("installed".to_string(), index)),
                "the installed hook must fire for member {index}: {seen:?}"
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn dead_stage_reclaim_multi_stash_is_all_or_nothing() {
        let root =
            std::env::temp_dir().join(format!("mcp-restore-reclaim-multi-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let stage = root.join(".restored.restore-0-deadbeef");
        std::fs::create_dir_all(&stage).unwrap();
        std::fs::write(stage.join("creator-pid"), b"0").unwrap();
        std::fs::write(stage.join("stash-0"), b"zero-only-copy").unwrap();
        std::fs::write(stage.join("stash-1"), b"one-only-copy").unwrap();

        let wal0 = {
            let mut os = root.join("restored").as_os_str().to_os_string();
            os.push(RESTORE_COMPANION_SUFFIXES[0]);
            std::path::PathBuf::from(os)
        };
        let wal1 = {
            let mut os = root.join("restored").as_os_str().to_os_string();
            os.push(RESTORE_COMPANION_SUFFIXES[1]);
            std::path::PathBuf::from(os)
        };
        std::fs::write(&wal1, b"foreign").unwrap();

        let reclaimed = reclaim_dead_stage_dir(&stage).expect("reclaim should not error");
        assert!(!reclaimed, "a blocked stash must refuse the whole reclaim");
        assert_eq!(
            std::fs::read(stage.join("stash-0")).unwrap(),
            b"zero-only-copy",
            "an earlier stash must stay in the stage when a later one is blocked"
        );
        assert_eq!(
            std::fs::read(stage.join("stash-1")).unwrap(),
            b"one-only-copy"
        );
        assert!(
            !wal0.exists(),
            "the undo of an earlier reservation must leave the dest empty"
        );
        assert_eq!(std::fs::read(&wal1).unwrap(), b"foreign");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn dead_stage_reclaim_undo_pins_a_symlink_stash_without_following_it() {
        // Codex P2: the undo opened the stash with `File::open`, following a
        // symlink stash to its target. The reservation at the companion path
        // is a hard link to the symlink itself, so comparing it against the
        // target's inode rejected our own reservation and left the companion
        // occupied. The identity must be pinned without following the link.
        let root = std::env::temp_dir().join(format!(
            "mcp-restore-reclaim-symlink-stash-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let stage = root.join(".restored.restore-0-deadbeef");
        std::fs::create_dir_all(&stage).unwrap();
        std::fs::write(stage.join("creator-pid"), b"0").unwrap();
        let link_target = root.join("stash-target");
        std::fs::write(&link_target, b"target-bytes").unwrap();
        std::os::unix::fs::symlink(&link_target, stage.join("stash-0")).unwrap();
        std::fs::write(stage.join("stash-1"), b"one-only-copy").unwrap();

        let wal0 = {
            let mut os = root.join("restored").as_os_str().to_os_string();
            os.push(RESTORE_COMPANION_SUFFIXES[0]);
            std::path::PathBuf::from(os)
        };
        let wal1 = {
            let mut os = root.join("restored").as_os_str().to_os_string();
            os.push(RESTORE_COMPANION_SUFFIXES[1]);
            std::path::PathBuf::from(os)
        };
        // Block the second reservation so the first one is undone.
        std::fs::write(&wal1, b"foreign").unwrap();

        let reclaimed = reclaim_dead_stage_dir(&stage).expect("reclaim should not error");
        assert!(!reclaimed, "a blocked stash must refuse the whole reclaim");
        assert!(
            std::fs::symlink_metadata(&wal0).is_err(),
            "the undo must remove the reservation it made for a symlink stash"
        );
        assert_eq!(
            std::fs::read(&wal1).unwrap(),
            b"foreign",
            "a foreign companion is never overwritten"
        );
        assert!(
            stage.join("stash-0").symlink_metadata().is_ok(),
            "the stash keeps the only copy of the symlink"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(windows)]
    #[test]
    fn open_pinned_nofollow_pins_a_symlink_itself_on_windows() {
        use std::os::windows::fs::MetadataExt;
        let root =
            std::env::temp_dir().join(format!("mcp-restore-nofollow-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let target = root.join("target");
        std::fs::write(&target, b"target-bytes").unwrap();
        let link = root.join("link");
        std::os::windows::fs::symlink_file(&target, &link)
            .expect("the Windows fixture must create a symlink");
        let pinned = open_pinned_nofollow(&link).expect("the link opens as itself");
        let pinned_meta = pinned.metadata().unwrap();
        let link_meta = std::fs::symlink_metadata(&link).unwrap();
        assert_ne!(
            pinned_meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT,
            0,
            "the pinned handle must be the reparse point, not its target"
        );
        assert_eq!(
            pinned_meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT,
            link_meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT,
            "the pinned identity must match symlink_metadata of the link"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn stage_cleanup_sort_puts_stashes_last() {
        let mut names: Vec<std::ffi::OsString> = vec![
            "stash-0".into(),
            "member-0".into(),
            "creator-pid".into(),
            "stash-1".into(),
            "member-1".into(),
        ];
        names.sort_by_key(|n| stage_cleanup_sort_key(n.as_os_str()));
        let names: Vec<String> = names
            .into_iter()
            .map(|n| n.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            names,
            vec!["member-0", "creator-pid", "member-1", "stash-0", "stash-1"]
        );
    }

    /// P2-5: an entry swapped in after validation but before removal is
    /// renamed back, never deleted -- the quarantine step makes the removal
    /// identity-bound instead of check-then-unlink.
    #[cfg(target_os = "linux")]
    #[test]
    fn dead_stage_reclaim_never_deletes_an_entry_swapped_in_after_validation() {
        let root = std::env::temp_dir().join(format!(
            "mcp-restore-reclaim-swap-window-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let stage = root.join(".restored.restore-0-deadbeef");
        std::fs::create_dir_all(&stage).unwrap();
        std::fs::write(stage.join("creator-pid"), b"0").unwrap();
        std::fs::write(stage.join("member-0"), b"staged").unwrap();

        let swapped = stage.join("member-0");
        restore_commit_hook::arm(&stage, move |phase, _, path| {
            if phase == "reclaim_before_quarantine" && path == swapped.as_path() {
                std::fs::remove_file(path).unwrap();
                std::fs::write(path, b"foreign").unwrap();
            }
        });
        let reclaimed = reclaim_dead_stage_dir(&stage).expect("reclaim should not error");
        restore_commit_hook::disarm(&stage);

        assert!(!reclaimed, "a changed entry must stop the reclaim");
        assert_eq!(
            std::fs::read(stage.join("member-0")).unwrap(),
            b"foreign",
            "the swapped-in entry is renamed back, never deleted"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// P3-3: a stage whose marker write never landed is reclaimed after the
    /// grace period, and a fresh marker-less one is left alone.
    #[cfg(target_os = "linux")]
    #[test]
    fn dead_stage_reclaim_takes_a_markerless_dir_only_after_grace() {
        let root = std::env::temp_dir().join(format!(
            "mcp-restore-reclaim-markerless-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let stage = root.join(".restored.restore-0-deadbeef");
        std::fs::create_dir_all(&stage).unwrap();
        std::fs::write(stage.join("member-0"), b"staged").unwrap();

        assert!(
            !reclaim_dead_stage_dir(&stage).expect("fresh marker-less scan"),
            "a fresh marker-less dir may be a live restore"
        );
        assert!(stage.exists());

        let old = std::time::SystemTime::now()
            - RESTORE_STAGE_MARKER_GRACE
            - std::time::Duration::from_secs(60);
        std::fs::File::open(&stage)
            .unwrap()
            .set_modified(old)
            .unwrap();
        assert!(
            reclaim_dead_stage_dir(&stage).expect("old marker-less reclaim"),
            "a marker-less dir older than the grace period is a crash leftover"
        );
        assert!(!stage.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// P2-6: a crash between two renames is recovered from the journal --
    /// the fully installed set is kept, a partial one is undone.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_crashed_commit_is_recovered_from_its_journal() {
        let root =
            std::env::temp_dir().join(format!("mcp-restore-journal-replay-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let target = root.join("restored");
        std::fs::write(&target, b"store").unwrap();
        let wal = {
            let mut os = target.as_os_str().to_os_string();
            os.push(".wal");
            std::path::PathBuf::from(os)
        };
        std::fs::write(&wal, b"new-wal").unwrap();
        let store_id = JournalIdentity::of(&std::fs::symlink_metadata(&target).unwrap());

        // Every member recorded installed: the set is kept.
        let stage = root.join(".restored.restore-0-deadbeef");
        std::fs::create_dir_all(&stage).unwrap();
        std::fs::write(stage.join("creator-pid"), b"0").unwrap();
        std::fs::write(stage.join("stash-0"), b"old-wal").unwrap();
        let wal_id = JournalIdentity::of(&std::fs::symlink_metadata(&wal).unwrap());
        std::fs::write(
            stage.join("commit-journal"),
            format!(
                "set 2\nm 0 0 {}\ni 0\nm 1 1 {}\ni 1\n",
                store_id.encode(),
                wal_id.encode()
            ),
        )
        .unwrap();
        assert!(
            reclaim_dead_stage_dir(&stage).expect("journal replay"),
            "a fully installed set is kept"
        );
        assert_eq!(std::fs::read(&target).unwrap(), b"store");
        assert_eq!(std::fs::read(&wal).unwrap(), b"new-wal");
        assert!(!stage.exists());

        // The second rename never landed: the partial set is undone.
        std::fs::remove_file(&wal).unwrap();
        let stage = root.join(".restored.restore-0-feedface");
        std::fs::create_dir_all(&stage).unwrap();
        std::fs::write(stage.join("creator-pid"), b"0").unwrap();
        std::fs::write(stage.join("stash-0"), b"old-wal").unwrap();
        std::fs::write(stage.join("member-1"), b"staged-wal").unwrap();
        let member_id =
            JournalIdentity::of(&std::fs::symlink_metadata(stage.join("member-1")).unwrap());
        std::fs::write(
            stage.join("commit-journal"),
            format!(
                "set 2\nm 0 0 {}\ni 0\nm 1 1 {}\n",
                store_id.encode(),
                member_id.encode()
            ),
        )
        .unwrap();
        assert!(
            reclaim_dead_stage_dir(&stage).expect("journal replay"),
            "a partial set is undone"
        );
        assert!(!target.exists(), "the installed store is removed again");
        assert_eq!(
            std::fs::read(&wal).unwrap(),
            b"old-wal",
            "the stashed companion is put back"
        );
        assert!(!stage.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn dead_stage_reclaim_releases_reservations_when_cleanup_changes() {
        let root = std::env::temp_dir().join(format!(
            "mcp-restore-reclaim-changed-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let stage = root.join(".restored.restore-0-deadbeef");
        std::fs::create_dir_all(&stage).unwrap();
        std::fs::write(stage.join("creator-pid"), b"0").unwrap();
        std::fs::write(stage.join("stash-0"), b"only-copy").unwrap();
        std::fs::write(stage.join("member-0"), b"staged").unwrap();
        let wal0 = {
            let mut os = root.join("restored").as_os_str().to_os_string();
            os.push(RESTORE_COMPANION_SUFFIXES[0]);
            std::path::PathBuf::from(os)
        };

        let swapped = stage.join("member-0");
        restore_commit_hook::arm(&stage, move |phase, _, path| {
            if phase == "reclaim_before_unlink" && path == swapped.as_path() {
                // Same name, different inode: cleanup must notice and stop.
                std::fs::remove_file(path).unwrap();
                std::fs::write(path, b"swapped").unwrap();
            }
        });
        let reclaimed = reclaim_dead_stage_dir(&stage).expect("reclaim should not error");
        restore_commit_hook::disarm(&stage);

        assert!(!reclaimed, "a changed stage must not be reclaimed");
        assert!(
            !wal0.exists(),
            "the reservation must be released when cleanup stops"
        );
        assert_eq!(std::fs::read(stage.join("stash-0")).unwrap(), b"only-copy");
        assert_eq!(std::fs::read(stage.join("member-0")).unwrap(), b"swapped");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn dead_stage_reclaim_self_heals_a_crashed_reservation() {
        let root = std::env::temp_dir().join(format!(
            "mcp-restore-reclaim-crash-reserved-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let stage = root.join(".restored.restore-0-deadbeef");
        std::fs::create_dir_all(&stage).unwrap();
        std::fs::write(stage.join("creator-pid"), b"0").unwrap();
        std::fs::write(stage.join("stash-0"), b"only-copy").unwrap();

        let wal0 = {
            let mut os = root.join("restored").as_os_str().to_os_string();
            os.push(RESTORE_COMPANION_SUFFIXES[0]);
            std::path::PathBuf::from(os)
        };
        // Simulate crash after reservation hard_link but before cleanup.
        std::fs::hard_link(stage.join("stash-0"), &wal0).unwrap();

        let reclaimed = reclaim_dead_stage_dir(&stage).expect("reclaim should not error");
        assert!(reclaimed, "a crashed reservation should be self-healed");
        assert_eq!(std::fs::read(&wal0).unwrap(), b"only-copy");
        assert!(!stage.exists(), "stage should be removed after self-heal");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn dead_stage_reclaim_preserves_sole_copy_when_stash_missing_before_undo() {
        let root = std::env::temp_dir().join(format!(
            "mcp-restore-reclaim-missing-stash-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let stage = root.join(".restored.restore-0-deadbeef");
        std::fs::create_dir_all(&stage).unwrap();
        std::fs::write(stage.join("creator-pid"), b"0").unwrap();
        std::fs::write(stage.join("stash-0"), b"only-copy").unwrap();
        std::fs::write(stage.join("member-0"), b"staged").unwrap();
        let wal0 = {
            let mut os = root.join("restored").as_os_str().to_os_string();
            os.push(RESTORE_COMPANION_SUFFIXES[0]);
            std::path::PathBuf::from(os)
        };

        let stash0 = stage.join("stash-0");
        restore_commit_hook::arm(&stage, move |phase, _pos, path| {
            if phase == "reclaim_before_unlink" && path == stash0.as_path() {
                // Simulate crash window: stash already gone, then validation fails.
                std::fs::remove_file(path).unwrap();
            }
        });
        let reclaimed = reclaim_dead_stage_dir(&stage).expect("reclaim should not error");
        restore_commit_hook::disarm(&stage);

        assert!(!reclaimed, "missing stash must fail closed");
        assert_eq!(
            std::fs::read(&wal0).unwrap(),
            b"only-copy",
            "destination hard link is the sole remaining copy and must be preserved"
        );
        assert!(
            !stage.join("stash-0").exists(),
            "stash was already gone in the simulated crash window"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn dead_stage_reclaim_preserves_all_companions_when_multi_stash_missing_before_undo() {
        let root = std::env::temp_dir().join(format!(
            "mcp-restore-reclaim-multi-missing-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let stage = root.join(".restored.restore-0-deadbeef");
        std::fs::create_dir_all(&stage).unwrap();
        std::fs::write(stage.join("creator-pid"), b"0").unwrap();
        std::fs::write(stage.join("stash-0"), b"copy-0").unwrap();
        std::fs::write(stage.join("stash-1"), b"copy-1").unwrap();
        std::fs::write(stage.join("member-0"), b"staged").unwrap();
        let wal0 = {
            let mut os = root.join("restored").as_os_str().to_os_string();
            os.push(RESTORE_COMPANION_SUFFIXES[0]);
            std::path::PathBuf::from(os)
        };
        let wal1 = {
            let mut os = root.join("restored").as_os_str().to_os_string();
            os.push(RESTORE_COMPANION_SUFFIXES[1]);
            std::path::PathBuf::from(os)
        };

        let stash_seen = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        restore_commit_hook::arm(&stage, move |phase, _pos, path| {
            if phase != "reclaim_before_unlink" {
                return;
            }
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if !name.starts_with("stash-") {
                return;
            }
            let seen = stash_seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if seen == 1 {
                // First stash was already unlinked by normal cleanup; delete the
                // second stash to force the missing-stash undo path with both gone.
                let _ = std::fs::remove_file(path);
            }
        });
        let reclaimed = reclaim_dead_stage_dir(&stage).expect("reclaim should not error");
        restore_commit_hook::disarm(&stage);

        assert!(!reclaimed, "missing stash must fail closed");
        assert_eq!(
            std::fs::read(&wal0).unwrap(),
            b"copy-0",
            "stash-0 sole copy preserved"
        );
        assert_eq!(
            std::fs::read(&wal1).unwrap(),
            b"copy-1",
            "stash-1 sole copy preserved"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn dead_stage_reclaim_preserves_foreign_dest_when_stash_missing_before_undo() {
        let root = std::env::temp_dir().join(format!(
            "mcp-restore-reclaim-foreign-missing-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let stage = root.join(".restored.restore-0-deadbeef");
        std::fs::create_dir_all(&stage).unwrap();
        std::fs::write(stage.join("creator-pid"), b"0").unwrap();
        std::fs::write(stage.join("stash-0"), b"only-copy").unwrap();
        std::fs::write(stage.join("member-0"), b"staged").unwrap();
        let wal0 = {
            let mut os = root.join("restored").as_os_str().to_os_string();
            os.push(RESTORE_COMPANION_SUFFIXES[0]);
            std::path::PathBuf::from(os)
        };

        let stash0 = stage.join("stash-0");
        let foreign = wal0.clone();
        restore_commit_hook::arm(&stage, move |phase, _pos, path| {
            if phase == "reclaim_before_unlink" && path == stash0.as_path() {
                // Replace destination with foreign content, then remove stash so
                // undo takes the missing-stash path.
                std::fs::remove_file(&foreign).unwrap();
                std::fs::write(&foreign, b"foreign").unwrap();
                std::fs::remove_file(path).unwrap();
            }
        });
        let reclaimed = reclaim_dead_stage_dir(&stage).expect("reclaim should not error");
        restore_commit_hook::disarm(&stage);

        assert!(!reclaimed, "missing stash must fail closed");
        assert_eq!(
            std::fs::read(&wal0).unwrap(),
            b"foreign",
            "foreign destination must never be overwritten or deleted"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn dead_stage_reclaim_never_deletes_an_entry_planted_after_scan() {
        let root = std::env::temp_dir().join(format!(
            "mcp-restore-reclaim-planted-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let stage = root.join(".restored.restore-0-deadbeef");
        std::fs::create_dir_all(&stage).unwrap();
        std::fs::write(stage.join("creator-pid"), b"0").unwrap();
        std::fs::write(stage.join("stash-0"), b"only-copy").unwrap();

        let planted_stage = stage.clone();
        restore_commit_hook::arm(&stage, move |phase, _, _| {
            if phase == "reclaim_scanned" {
                std::fs::write(planted_stage.join("intruder"), b"planted after scan").unwrap();
            }
        });
        let reclaimed = reclaim_dead_stage_dir(&stage).expect("reclaim should not error");
        restore_commit_hook::disarm(&stage);
        assert!(!reclaimed, "a changed stage must not be reclaimed");
        assert_eq!(
            std::fs::read(stage.join("intruder")).unwrap(),
            b"planted after scan",
            "an entry that appeared after the scan must never be deleted"
        );
        assert_eq!(std::fs::read(stage.join("stash-0")).unwrap(), b"only-copy");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn dead_stage_reclaim_reclaims_a_retained_same_process_stage() {
        let root =
            std::env::temp_dir().join(format!("mcp-restore-reclaim-self-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let stage = root.join(format!(".restored.restore-{}-deadbeef", std::process::id()));
        std::fs::create_dir_all(&stage).unwrap();
        std::fs::write(stage.join("creator-pid"), std::process::id().to_string()).unwrap();

        assert!(
            reclaim_dead_stage_dir(&stage).expect("reclaim should not error"),
            "a stage this process retained (not live) must be reclaimable"
        );
        assert!(!stage.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn dead_stage_reclaim_refuses_a_live_same_process_stage() {
        let root = std::env::temp_dir().join(format!(
            "mcp-restore-reclaim-self-live-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let stage = root.join(format!(".restored.restore-{}-cafebabe", std::process::id()));
        std::fs::create_dir_all(&stage).unwrap();
        std::fs::write(stage.join("creator-pid"), std::process::id().to_string()).unwrap();
        register_live_stage(&stage);

        let reclaimed = reclaim_dead_stage_dir(&stage).expect("reclaim should not error");
        forget_live_stage(&stage);
        assert!(
            !reclaimed,
            "a live same-process stage must not be reclaimed"
        );
        assert!(stage.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn retained_stage_warning_names_the_stage_dir() {
        let stage = std::env::temp_dir().join("mcp-restore-warning-visible");
        let warning = retained_stage_warning(&stage);
        assert!(
            warning.contains(&stage.display().to_string()),
            "the warning must name the retained stage: {warning}"
        );
        assert!(warning.contains("manual recovery"));
    }

    #[test]
    fn restore_commit_rollback_preserves_a_swapped_foreign_dest() {
        let root =
            std::env::temp_dir().join(format!("mcp-restore-commit-swap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let snapshot = root.join("snapshot");
        std::fs::create_dir_all(&snapshot).unwrap();
        std::fs::write(snapshot.join("ladybug.store"), b"store-bytes").unwrap();
        std::fs::write(snapshot.join("ladybug.store.wal"), b"wal-bytes").unwrap();
        let target = root.join("restored");

        restore_commit_hook::arm(&root, move |phase, index, path| {
            if phase == "installed" && index == 0 {
                // A same-account actor swaps the just-installed member.
                std::fs::remove_file(path).unwrap();
                std::fs::write(path, b"foreign").unwrap();
            }
            if phase == "before_install" && index == 1 {
                // Block the second install so the first one is rolled back.
                std::fs::create_dir_all(path).unwrap();
            }
        });
        let result = copy_snapshot_into_place(&snapshot, &target);
        restore_commit_hook::disarm(&root);

        assert!(result.is_err(), "the blocked second install must roll back");
        assert_eq!(
            std::fs::read(&target).unwrap(),
            b"foreign",
            "the foreign replacement must survive the real rollback path"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn restore_commit_rejects_a_staged_rewrite_after_hashing() {
        // Codex P2: the install check compared a fresh `handle.metadata()`
        // against the installed path, so an in-place rewrite of the staged
        // file after hashing (same inode, same length) still matched and the
        // unverified bytes were installed. The metadata captured at hashing
        // time must be what the install is validated against.
        let root =
            std::env::temp_dir().join(format!("mcp-restore-staged-rewrite-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let snapshot = root.join("snapshot");
        std::fs::create_dir_all(&snapshot).unwrap();
        std::fs::write(snapshot.join("ladybug.store"), b"AAAA").unwrap();
        std::fs::write(snapshot.join("ladybug.store.wal"), b"wal-bytes").unwrap();
        let target = root.join("restored");

        restore_commit_hook::arm(&root, move |phase, index, path| {
            if phase == "before_install" && index == 0 {
                // Rewrite the staged copy in place: same inode, same length,
                // new bytes -- exactly what a fresh handle.metadata() cannot
                // tell apart from the file that was hashed.
                let parent = path.parent().unwrap();
                for entry in std::fs::read_dir(parent).unwrap().flatten() {
                    let member = entry.path().join("member-0");
                    if member.is_file() {
                        std::fs::write(&member, b"BBBB").unwrap();
                    }
                }
            }
        });
        let result = copy_snapshot_into_place(&snapshot, &target);
        restore_commit_hook::disarm(&root);

        assert!(
            result.is_err(),
            "a staged member rewritten after hashing must not be installed: {result:?}"
        );
        assert!(
            !target.exists() || std::fs::read(&target).unwrap() != b"BBBB",
            "the unverified bytes must never be installed"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn restore_stashing_unwind_restores_already_stashed_companions() {
        let root =
            std::env::temp_dir().join(format!("mcp-restore-stash-unwind-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let snapshot = root.join("snapshot");
        std::fs::create_dir_all(&snapshot).unwrap();
        std::fs::write(snapshot.join("ladybug.store"), b"store-bytes").unwrap();
        std::fs::write(snapshot.join("ladybug.store.wal"), b"wal-bytes").unwrap();
        let target = root.join("restored");
        let first = {
            let mut os = target.as_os_str().to_os_string();
            os.push(RESTORE_COMPANION_SUFFIXES[0]);
            std::path::PathBuf::from(os)
        };
        let second = {
            let mut os = target.as_os_str().to_os_string();
            os.push(RESTORE_COMPANION_SUFFIXES[1]);
            std::path::PathBuf::from(os)
        };
        std::fs::write(&first, b"original-first").unwrap();
        std::fs::write(&second, b"original-second").unwrap();

        restore_commit_hook::arm(&root, move |phase, index, path| {
            if phase == "before_stash" && index == 1 {
                // Make the second stash rename fail after the first succeeded.
                std::fs::create_dir_all(path).unwrap();
            }
        });
        let result = copy_snapshot_into_place(&snapshot, &target);
        restore_commit_hook::disarm(&root);

        assert!(result.is_err(), "a failed stash must abort the restore");
        assert_eq!(
            std::fs::read(&first).unwrap(),
            b"original-first",
            "an already-stashed companion must be put back"
        );
        assert_eq!(std::fs::read(&second).unwrap(), b"original-second");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn staged_identity_oracle_rejects_a_ctime_only_change() {
        let base = StagedIdentity {
            dev: 1,
            ino: 2,
            len: 3,
            ctime: 10,
            ctime_nsec: 20,
        };
        assert!(staged_identities_match(&base, &base));
        assert!(
            !staged_identities_match(&base, &StagedIdentity { ctime: 11, ..base }),
            "a changed ctime must change the identity"
        );
        assert!(
            !staged_identities_match(
                &base,
                &StagedIdentity {
                    ctime_nsec: 21,
                    ..base
                }
            ),
            "a changed ctime nanosecond must change the identity"
        );
    }

    #[cfg(unix)]
    #[test]
    fn pinned_identity_oracle_rejects_a_file_type_change() {
        let base = PinnedIdentity {
            dev: 1,
            ino: 2,
            len: 3,
            mode_kind: u64::from(libc::S_IFREG),
        };
        assert!(pinned_identities_match(&base, &base));
        assert!(
            !pinned_identities_match(
                &base,
                &PinnedIdentity {
                    mode_kind: u64::from(libc::S_IFDIR),
                    ..base
                }
            ),
            "a file-type change must fail closed"
        );
    }

    #[test]
    fn rollback_stash_restore_refuses_an_occupied_dest() {
        let root =
            std::env::temp_dir().join(format!("mcp-restore-stash-occupied-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let stage = root.join("stage");
        std::fs::create_dir_all(&stage).unwrap();
        let prev = stage.join("stash-0");
        std::fs::write(&prev, b"only-copy-wal").unwrap();
        let dest = root.join("restored.wal");
        std::fs::write(&dest, b"foreign-wal").unwrap();

        assert!(
            !restore_stashed_companion_if_empty(&prev, &dest),
            "an occupied destination must refuse the stash restore"
        );
        assert_eq!(
            std::fs::read(&dest).unwrap(),
            b"foreign-wal",
            "foreign companion must survive byte-identical"
        );
        assert_eq!(
            std::fs::read(&prev).unwrap(),
            b"only-copy-wal",
            "stash must stay intact for manual recovery"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rollback_stash_restore_restores_an_empty_dest() {
        let root =
            std::env::temp_dir().join(format!("mcp-restore-stash-empty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let stage = root.join("stage");
        std::fs::create_dir_all(&stage).unwrap();
        let prev = stage.join("stash-0");
        std::fs::write(&prev, b"only-copy-wal").unwrap();
        let dest = root.join("restored.wal");

        assert!(
            restore_stashed_companion_if_empty(&prev, &dest),
            "an empty destination must receive the stashed companion"
        );
        assert_eq!(
            std::fs::read(&dest).unwrap(),
            b"only-copy-wal",
            "sole-copy companion must be restored"
        );
        assert!(!prev.exists(), "restored stash must no longer exist");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn stash_restore_multi_keeps_stage_when_one_dest_is_occupied() {
        let root =
            std::env::temp_dir().join(format!("mcp-restore-stash-multi-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let stage = root.join("stage");
        std::fs::create_dir_all(&stage).unwrap();

        let prev0 = stage.join("stash-0");
        std::fs::write(&prev0, b"zero-only-copy").unwrap();
        let prev1 = stage.join("stash-1");
        std::fs::write(&prev1, b"one-only-copy").unwrap();
        let dest0 = root.join("dest0");
        std::fs::write(&dest0, b"foreign").unwrap();
        let dest1 = root.join("dest1");

        let stashed = vec![
            (prev0.clone(), dest0.clone()),
            (prev1.clone(), dest1.clone()),
        ];
        assert!(
            !restore_stashed_companions(&stashed, &stage),
            "an occupied stash dest must leave the stage intact"
        );
        assert_eq!(
            std::fs::read(&dest0).unwrap(),
            b"foreign",
            "foreign companion must not be overwritten"
        );
        assert_eq!(
            std::fs::read(&dest1).unwrap(),
            b"one-only-copy",
            "the unblocked stash must still be restored"
        );
        assert_eq!(
            std::fs::read(&prev0).unwrap(),
            b"zero-only-copy",
            "blocked stash must survive in the kept stage dir"
        );
        assert!(
            stage.exists(),
            "stage dir must be kept with the blocked stash"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rename_noreplace_concurrent_writers_never_clobber_dest() {
        // Strict RED/GREEN: old check-then-rename lets multiple winners overwrite
        // dest. rename_noreplace must yield exactly one winner and never clobber.
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Barrier};

        let root =
            std::env::temp_dir().join(format!("mcp-restore-noreplace-race-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let dest = root.join("dest");

        let n: usize = 8;
        let barrier = Arc::new(Barrier::new(n));
        let ok_count = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();
        for i in 0..n {
            let barrier = Arc::clone(&barrier);
            let ok_count = Arc::clone(&ok_count);
            let dest = dest.clone();
            let src = root.join(format!("src-{i}"));
            let payload = format!("payload-{i}").into_bytes();
            std::fs::write(&src, &payload).unwrap();
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                match rename_noreplace(&src, &dest) {
                    Ok(()) => {
                        ok_count.fetch_add(1, Ordering::SeqCst);
                        (i, true, payload)
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => (i, false, payload),
                    Err(e) => panic!("unexpected rename_noreplace error: {e}"),
                }
            }));
        }

        let mut winner = None;
        for h in handles {
            let (i, won, payload) = h.join().unwrap();
            let src = root.join(format!("src-{i}"));
            if won {
                assert!(winner.is_none(), "more than one winner clobbered dest");
                winner = Some(payload);
                assert!(!src.exists(), "winning src must be moved away");
            } else {
                assert!(
                    src.exists(),
                    "loser src must remain intact when dest was occupied"
                );
                assert_eq!(
                    std::fs::read(&src).unwrap(),
                    format!("payload-{i}").into_bytes()
                );
            }
        }

        assert_eq!(
            ok_count.load(Ordering::SeqCst),
            1,
            "exactly one writer must win"
        );
        let winner = winner.expect("one winner");
        assert_eq!(
            std::fs::read(&dest).unwrap(),
            winner,
            "dest must contain the winner's bytes untouched"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn restore_stashed_companion_if_empty_concurrent_writer_never_clobbers() {
        // Strict RED/GREEN for the real call site: when a writer occupies dest,
        // restore_stashed_companion_if_empty must refuse (false) and must not
        // overwrite the writer's bytes or lose the stash.
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Barrier};

        let root =
            std::env::temp_dir().join(format!("mcp-restore-stash-race-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let dest = root.join("dest.wal");

        let n: usize = 8;
        let barrier = Arc::new(Barrier::new(n + 1));
        let restored_count = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();

        // One stash restorer.
        let stash = root.join("stash-0");
        std::fs::write(&stash, b"STASH-PAYLOAD").unwrap();
        {
            let barrier = Arc::clone(&barrier);
            let restored_count = Arc::clone(&restored_count);
            let dest = dest.clone();
            let stash = stash.clone();
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                if restore_stashed_companion_if_empty(&stash, &dest) {
                    restored_count.fetch_add(1, Ordering::SeqCst);
                }
            }));
        }

        // N concurrent writers racing to occupy dest with distinct bytes.
        for i in 0..n {
            let barrier = Arc::clone(&barrier);
            let dest = dest.clone();
            let src = root.join(format!("writer-{i}"));
            let payload = format!("FOREIGN-{i}").into_bytes();
            std::fs::write(&src, &payload).unwrap();
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                // Writer uses the same no-replace primitive (models a safe writer).
                let _ = rename_noreplace(&src, &dest);
            }));
        }

        for h in handles {
            h.join().unwrap();
        }

        let dest_bytes = std::fs::read(&dest).expect("dest must exist");
        let stash_exists = stash.exists();
        let restored = restored_count.load(Ordering::SeqCst);

        // Exactly one actor (restorer or one writer) won the dest.
        assert!(
            restored <= 1,
            "restore_stashed_companion_if_empty must not report success more than once"
        );
        let dest_is_stash = dest_bytes == b"STASH-PAYLOAD";
        let dest_is_foreign = dest_bytes.starts_with(b"FOREIGN-");
        assert!(
            dest_is_stash || dest_is_foreign,
            "dest corrupted/clobbered: {:?}",
            String::from_utf8_lossy(&dest_bytes)
        );
        if dest_is_stash {
            assert_eq!(restored, 1, "stash bytes present but restore not counted");
            assert!(!stash_exists, "stash must be consumed when restore wins");
        } else {
            assert_eq!(
                restored, 0,
                "foreign bytes present but restore reported success"
            );
            assert!(stash_exists, "stash must remain when writer won");
            assert_eq!(
                std::fs::read(&stash).unwrap(),
                b"STASH-PAYLOAD",
                "stash bytes must be intact when writer won"
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn stash_restore_multi_drops_stage_when_all_dests_are_empty() {
        let root =
            std::env::temp_dir().join(format!("mcp-restore-stash-all-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let stage = root.join("stage");
        std::fs::create_dir_all(&stage).unwrap();

        let prev0 = stage.join("stash-0");
        std::fs::write(&prev0, b"zero").unwrap();
        let prev1 = stage.join("stash-1");
        std::fs::write(&prev1, b"one").unwrap();
        let dest0 = root.join("dest0");
        let dest1 = root.join("dest1");

        let stashed = vec![(prev0, dest0.clone()), (prev1, dest1.clone())];
        assert!(
            restore_stashed_companions(&stashed, &stage),
            "all-empty destinations must restore every stash"
        );
        assert_eq!(std::fs::read(&dest0).unwrap(), b"zero");
        assert_eq!(std::fs::read(&dest1).unwrap(), b"one");
        assert!(!stage.exists(), "fully restored stage dir must be dropped");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn global_addr_flag_parses_before_and_after_subcommand() {
        let before =
            Cli::try_parse_from(["neurostrata-mcp", "--addr", "127.0.0.2:34444", "daemon"])
                .expect("global flag before the subcommand parses");
        assert_eq!(before.addr.as_deref(), Some("127.0.0.2:34444"));
        assert!(matches!(before.command, Some(Commands::Daemon { .. })));

        let after = Cli::try_parse_from(["neurostrata-mcp", "status", "--addr", "127.0.0.3:35555"])
            .expect("global flag after the subcommand parses");
        assert_eq!(after.addr.as_deref(), Some("127.0.0.3:35555"));
        assert!(matches!(after.command, Some(Commands::Status)));

        let default = Cli::try_parse_from(["neurostrata-mcp", "status"])
            .expect("status parses without --addr");
        assert_eq!(default.addr, None);

        let passthrough = Cli::try_parse_from([
            "neurostrata-mcp",
            "run",
            "my-plugin",
            "--",
            "--addr",
            "127.0.0.9:1",
        ])
        .expect("run still accepts arbitrary trailing arguments");
        assert_eq!(passthrough.addr, None);
        match passthrough.command {
            Some(Commands::Run { program, args }) => {
                assert_eq!(program, "my-plugin");
                assert_eq!(args, vec!["--addr".to_string(), "127.0.0.9:1".to_string()]);
            }
            other => panic!("expected Run, got {:?}", other),
        }
    }

    #[test]
    fn a_mistyped_subcommand_is_an_error_not_an_execution() {
        let parsed = Cli::try_parse_from(["neurostrata-mcp", "lsit"]);
        assert!(
            parsed.is_err(),
            "a typo must never reach std::process::Command"
        );
    }

    #[test]
    fn bench_subcommand_parses() {
        let cli = Cli::try_parse_from([
            "neurostrata-mcp",
            "bench",
            "--suite",
            "all",
            "--iterations",
            "2",
            "--max-regression-pct",
            "10.0",
            "--record-metrics",
            "ns",
        ])
        .expect("bench parses");
        assert!(matches!(cli.command, Some(Commands::Bench { .. })));
    }

    #[test]
    fn source_id_option_parses_with_existing_export_flags() {
        let cli = Cli::try_parse_from([
            "neurostrata-mcp",
            "export-graph",
            "./graph.json",
            "--source-id",
            "source-a",
            "--exclude-superseded",
            "--include-archived",
        ])
        .expect("export-graph source selection parses");

        assert!(matches!(
            cli.command,
            Some(Commands::ExportGraph {
                out_path: Some(path),
                source_id: Some(source_id),
                exclude_superseded: true,
                include_archived: true,
                ..
            }) if path == "./graph.json" && source_id == "source-a"
        ));
    }

    #[test]
    fn project_context_bind_parses_source_id_and_path() {
        let cli = Cli::try_parse_from([
            "neurostrata-mcp",
            "project-context",
            "bind",
            "source-a",
            "/tmp/project/.NeuroStrata",
        ])
        .expect("project-context bind parses");

        assert!(matches!(
            cli.command,
            Some(Commands::ProjectContext {
                action: ProjectContextCommands::Bind {
                    source_id,
                    marker_path
                }
            }) if source_id == "source-a"
                && marker_path == std::path::Path::new("/tmp/project/.NeuroStrata")
        ));
    }

    #[test]
    fn project_context_list_parses_without_arguments() {
        let cli = Cli::try_parse_from(["neurostrata-mcp", "project-context", "list"])
            .expect("project-context list parses");

        assert!(matches!(
            cli.command,
            Some(Commands::ProjectContext {
                action: ProjectContextCommands::List
            })
        ));
    }

    #[test]
    fn project_context_unbind_parses_source_id() {
        let cli = Cli::try_parse_from(["neurostrata-mcp", "project-context", "unbind", "source-a"])
            .expect("project-context unbind parses");

        assert!(matches!(
            cli.command,
            Some(Commands::ProjectContext {
                action: ProjectContextCommands::Unbind { source_id }
            }) if source_id == "source-a"
        ));
    }

    #[test]
    fn project_context_dispatch_persists_bind_lists_and_rejects_unknown_unbind() {
        let root = std::env::temp_dir().join(format!(
            "ns-project-context-dispatch-{}",
            uuid::Uuid::new_v4()
        ));
        let marker = root.join("project/.NeuroStrata");
        std::fs::create_dir_all(&marker).unwrap();
        let config_path = root.join("config.json");
        let db_path = root.join("db/ladybug.db");
        std::fs::write(
            &config_path,
            serde_json::json!({"db_path": db_path}).to_string(),
        )
        .unwrap();

        let bound = dispatch_project_context(
            &ProjectContextCommands::Bind {
                source_id: "source-a".to_string(),
                marker_path: marker.clone(),
            },
            &config_path,
        )
        .unwrap();
        let canonical = std::fs::canonicalize(&marker).unwrap();
        assert_eq!(bound, format!("Bound source-a to {}", canonical.display()));
        assert_eq!(
            Config::load_from(&config_path)
                .unwrap()
                .project_contexts
                .get("source-a"),
            Some(&canonical)
        );
        assert!(
            !db_path.exists(),
            "config dispatch never creates the database"
        );

        assert_eq!(
            dispatch_project_context(&ProjectContextCommands::List, &config_path).unwrap(),
            format!("source-a\t{}", canonical.display())
        );

        let original = std::fs::read(&config_path).unwrap();
        let error = dispatch_project_context(
            &ProjectContextCommands::Unbind {
                source_id: "unknown".to_string(),
            },
            &config_path,
        )
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Unknown project context source ID")
        );
        assert_eq!(std::fs::read(&config_path).unwrap(), original);

        assert_eq!(
            dispatch_project_context(
                &ProjectContextCommands::Unbind {
                    source_id: "source-a".to_string(),
                },
                &config_path,
            )
            .unwrap(),
            "Unbound source-a"
        );
        assert!(
            Config::load_from(&config_path)
                .unwrap()
                .project_contexts
                .is_empty()
        );
        assert!(!db_path.exists());
    }

    /// `set_hook_executable` is the only place the binary uses
    /// `std::os::unix::fs::PermissionsExt` -- the Windows build gates that
    /// branch out entirely, but the helper must compile and run on every
    /// target so a single call site replaces the inline block. On Unix the
    /// hook gets the executable bit; on Windows, git runs the hook via the
    /// filename (`.git/hooks/<name>` without an extension, executed through
    /// Git Bash) rather than POSIX permissions, so the helper is a no-op.
    #[cfg(unix)]
    #[test]
    fn set_hook_executable_marks_the_file_executable_on_unix() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!(
            "ns-set-hook-exec-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("pre-push");
        std::fs::write(&path, "#!/bin/sh\necho ok\n").unwrap();
        // Pre-condition: the file is not executable yet (umask-dependent, but
        // explicitly clear the bit so the assertion below is exact rather than
        // umask-dependent).
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        set_hook_executable(&path).expect("the chmod lands");
        let perms = std::fs::metadata(&path).unwrap().permissions();
        assert_eq!(
            perms.mode() & 0o111,
            0o111,
            "the executable bits are set for owner+group+other: {:o}",
            perms.mode()
        );
    }

    #[test]
    fn running_a_plugin_has_to_be_asked_for_by_name() {
        let cli = Cli::try_parse_from(["neurostrata-mcp", "run", "my-plugin", "--flag", "value"])
            .expect("run takes a program and passes its arguments through");

        match cli.command {
            Some(Commands::Run { program, args }) => {
                assert_eq!(program, "my-plugin");
                assert_eq!(args, vec!["--flag".to_string(), "value".to_string()]);
            }
            other => panic!("expected Run, got {:?}", other),
        }
    }

    #[test]
    fn equivalent_store_spellings_share_one_daemon_lock_path() {
        let root = std::env::temp_dir().join(format!("ns-lock-canon-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("store")).unwrap();
        let direct = root.join("store").join("ladybug.db");
        let dotted = root.join(".").join("store").join("ladybug.db");
        let detoured = root
            .join("store")
            .join("..")
            .join("store")
            .join("ladybug.db");
        assert_eq!(
            daemon_lock_path(&direct),
            daemon_lock_path(&dotted),
            "a `.` spelling derives the same lock file"
        );
        assert_eq!(
            daemon_lock_path(&direct),
            daemon_lock_path(&detoured),
            "a `..` spelling derives the same lock file"
        );
        // The lock for one spelling excludes a holder through another.
        let held = try_take_store_lock(&direct)
            .expect("the lock file can be opened")
            .expect("the first holder takes the lock");
        assert!(
            try_take_store_lock(&detoured)
                .expect("the lock file can be probed")
                .is_none(),
            "the detoured spelling probes the same, held lock"
        );
        drop(held);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_held_daemon_lock_is_seen_and_goes_with_its_holder() {
        let db = std::env::temp_dir()
            .join(format!("ns-daemon-lock-{}", uuid::Uuid::new_v4()))
            .join("ladybug.db");
        assert!(!daemon_holds_lock(&db), "nothing holds a fresh lock");

        let held = take_daemon_lock(&db).expect("the first daemon takes the lock");
        assert!(
            daemon_holds_lock(&db),
            "a live holder is visible to shutdown"
        );
        assert!(take_daemon_lock(&db).is_err(), "a second daemon is refused");

        drop(held);
        assert!(
            becomes_false_soon(|| daemon_holds_lock(&db)),
            "the lock is free once its holder is gone"
        );
    }

    /// A child process that another test forks shares this process's open
    /// files until it runs `exec`, and a `flock` lives on the open file, so a
    /// dropped lock can look held for that moment (#1037). `take_daemon_lock`
    /// and the shutdown wait loop retry; one-shot probes such as `status` do
    /// not. A test that checks "free" right after a drop waits up to 5 s.
    fn becomes_false_soon(mut still_held: impl FnMut() -> bool) -> bool {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while still_held() {
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        true
    }

    #[test]
    fn becomes_false_soon_retries_until_the_lock_reads_free() {
        let mut calls = 0;
        assert!(becomes_false_soon(|| {
            calls += 1;
            calls <= 2
        }));
        assert_eq!(calls, 3, "held twice, then free on the third read");
    }

    /// A smoke test under load: probes a just-dropped lock while other
    /// threads fork children, as parallel tests do. Forks are not frequent
    /// enough to hit the release window on every run, so it shows the probe
    /// copes with that load, not that each retry is needed.
    #[test]
    fn a_dropped_lock_reads_free_while_other_tests_spawn_children() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        /// Stops the spawners even if the test panics part way.
        struct StopOnDrop(std::sync::Arc<AtomicBool>);
        impl Drop for StopOnDrop {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Relaxed);
            }
        }
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let spawned = std::sync::Arc::new(AtomicUsize::new(0));
        // Children that could not be killed or reaped in time.
        let unreaped = std::sync::Arc::new(AtomicUsize::new(0));
        let stop_guard = StopOnDrop(stop.clone());
        let spawners: Vec<_> = (0..4)
            .map(|_| {
                let stop = stop.clone();
                let spawned = spawned.clone();
                let unreaped = unreaped.clone();
                std::thread::spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        let Ok(mut child) =
                            std::process::Command::new(std::env::current_exe().unwrap())
                                .arg("--list")
                                .stdout(std::process::Stdio::null())
                                .stderr(std::process::Stdio::null())
                                .spawn()
                        else {
                            std::thread::sleep(std::time::Duration::from_millis(5));
                            continue;
                        };
                        spawned.fetch_add(1, Ordering::Relaxed);
                        // A child that hangs is killed after 10 s, so the
                        // test never waits on it for ever.
                        let deadline =
                            std::time::Instant::now() + std::time::Duration::from_secs(10);
                        while matches!(child.try_wait(), Ok(None))
                            && std::time::Instant::now() < deadline
                        {
                            std::thread::sleep(std::time::Duration::from_millis(5));
                        }
                        if matches!(child.try_wait(), Ok(None)) {
                            let _ = child.kill();
                            // Reap the killed child, but never wait on it
                            // for more than another 5 s.
                            let reap_by =
                                std::time::Instant::now() + std::time::Duration::from_secs(5);
                            while matches!(child.try_wait(), Ok(None))
                                && std::time::Instant::now() < reap_by
                            {
                                std::thread::sleep(std::time::Duration::from_millis(5));
                            }
                        }
                        if !matches!(child.try_wait(), Ok(Some(_))) {
                            unreaped.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                })
            })
            .collect();
        // Probe only once children are being spawned.
        let warmup = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while spawned.load(Ordering::Relaxed) == 0 && std::time::Instant::now() < warmup {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(spawned.load(Ordering::Relaxed) > 0, "no child was spawned");
        // Probe at least 200 times, then until 8 more children have started
        // or 30 s have passed; at least one must start while the probes run.
        // The first lock that stays held ends the probes.
        let spawned_before_probes = spawned.load(Ordering::Relaxed);
        let probe_until = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let mut probes = 0;
        let mut stuck = false;
        while probes < 200
            || (spawned.load(Ordering::Relaxed) - spawned_before_probes < 8
                && std::time::Instant::now() < probe_until)
        {
            probes += 1;
            let root = std::env::temp_dir().join(format!("ns-spawn-lock-{}", uuid::Uuid::new_v4()));
            let db = root.join("ladybug.db");
            drop(take_daemon_lock(&db).expect("take the lock"));
            stuck = !becomes_false_soon(|| daemon_holds_lock(&db));
            let _ = std::fs::remove_dir_all(&root);
            if stuck {
                break;
            }
        }
        let spawned_during_probes = spawned.load(Ordering::Relaxed) - spawned_before_probes;
        drop(stop_guard);
        for spawner in spawners {
            spawner.join().unwrap();
        }
        assert!(!stuck, "a dropped lock stayed held");
        assert!(
            spawned_during_probes > 0,
            "no child was spawned while the probes ran"
        );
        assert_eq!(
            unreaped.load(Ordering::Relaxed),
            0,
            "a child was not killed and reaped"
        );
    }

    #[test]
    fn a_starting_daemon_waits_out_a_brief_holder() {
        let root = std::env::temp_dir().join(format!("ns-brief-lock-{}", uuid::Uuid::new_v4()));
        let db = root.join("ladybug.db");
        // Stands in for a status probe that took the free lock for a moment.
        let probe = take_daemon_lock(&db).expect("the probe takes the lock");
        let release = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(300));
            drop(probe);
        });
        let daemon = take_daemon_lock(&db);
        release.join().unwrap();
        assert!(
            daemon.is_ok(),
            "the daemon gets the lock once the probe lets go"
        );
        drop(daemon);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn shutdown_reads_only_the_exit_report_of_the_daemon_it_stops() {
        let root = std::env::temp_dir().join(format!("ns-exit-report-{}", uuid::Uuid::new_v4()));
        let db = root.join("ladybug.db");

        let first = take_daemon_lock(&db).expect("the first daemon takes the lock");
        let first_pid = match LockHolder::read(&db) {
            LockHolder::Pid(pid) => pid,
            other => panic!("taking the lock writes the process id, got {other:?}"),
        };
        assert_eq!(exit_report_of(&db, first_pid), None, "no report yet");
        std::fs::write(
            daemon_exit_report_path(&db),
            format!("{first_pid}\n{FINAL_CHECKPOINT_OK}"),
        )
        .unwrap();
        drop(first);

        // A new daemon takes the lock: the old report stays, and stays the old one's.
        let second = take_daemon_lock(&db).expect("a new daemon takes the lock");
        assert_eq!(
            exit_report_of(&db, first_pid).as_deref(),
            Some(FINAL_CHECKPOINT_OK),
            "shutdown still reads the stopped daemon's report"
        );
        assert_eq!(
            exit_report_of(&db, first_pid.wrapping_add(1)),
            None,
            "a report is never taken for another daemon's"
        );
        drop(second);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn shutdown_still_reads_a_report_an_older_daemon_left_in_the_lock_file() {
        let root = std::env::temp_dir().join(format!("ns-legacy-report-{}", uuid::Uuid::new_v4()));
        let db = root.join("ladybug.db");
        std::fs::create_dir_all(&root).unwrap();
        // What a daemon built before the separate exit report leaves behind.
        std::fs::write(daemon_lock_path(&db), FINAL_CHECKPOINT_OK).unwrap();
        assert_eq!(
            report_in_lock_file(&db).as_deref(),
            Some(FINAL_CHECKPOINT_OK)
        );

        // A current daemon empties the lock file, but parks the legacy
        // report so `shutdown` can read it even though it sees a replacement.
        let lock = take_daemon_lock(&db).expect("take the lock");
        assert_eq!(report_in_lock_file(&db), None);
        let current = LockHolder::Pid(std::process::id());
        assert_eq!(
            parked_legacy_report(&db, current).as_deref(),
            Some(FINAL_CHECKPOINT_OK)
        );
        assert_eq!(
            parked_legacy_report(&db, current),
            None,
            "stash is one-shot"
        );
        drop(lock);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `shutdown` stops the daemon that parked an older daemon's report, and
    /// it exits without a report of its own: the parked report is the older
    /// daemon's and must not be taken for this one's final checkpoint.
    #[test]
    fn shutdown_does_not_credit_a_parked_report_to_the_daemon_that_parked_it() {
        let root = std::env::temp_dir().join(format!("ns-parked-crash-{}", uuid::Uuid::new_v4()));
        let db = root.join("ladybug.db");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(daemon_lock_path(&db), FINAL_CHECKPOINT_OK).unwrap();
        let lock = take_daemon_lock(&db).expect("take the lock");
        drop(lock); // exits without writing an exit report
        let me = LockHolder::Pid(std::process::id());
        assert_eq!(stopped_daemon_report(&db, me, me, false), "");
        // The older daemon still gets its parked report, also when the wait
        // loop saw the lock free before the replacement took it.
        assert_eq!(
            stopped_daemon_report(&db, LockHolder::Legacy, me, false),
            FINAL_CHECKPOINT_OK
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn only_a_different_process_id_is_a_replacement() {
        let root = std::env::temp_dir().join(format!("ns-lock-holder-{}", uuid::Uuid::new_v4()));
        let db = root.join("ladybug.db");
        std::fs::create_dir_all(&root).unwrap();
        let pid_file = daemon_pid_path(&db);
        let holder_after = |text: &str| {
            std::fs::write(&pid_file, text).unwrap();
            LockHolder::read(&db)
        };

        let stopping = holder_after("4242");
        assert_eq!(stopping, LockHolder::Pid(4242));
        // Something that is not a process id.
        assert!(!stopping.replaced_by(holder_after(FINAL_CHECKPOINT_OK)));
        // A daemon that took the lock but has not written its id yet.
        assert!(!stopping.replaced_by(holder_after("")));
        // The same daemon.
        assert!(!stopping.replaced_by(holder_after("4242")));
        // A new daemon.
        assert!(stopping.replaced_by(holder_after("4343")));
        // Stopping an older daemon: the first process id seen is a new one.
        assert!(LockHolder::Legacy.replaced_by(holder_after("4343")));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_cli_command_holding_the_store_keeps_the_proxy_from_starting_a_daemon() {
        let root = std::env::temp_dir().join(format!("ns-cli-holds-{}", uuid::Uuid::new_v4()));
        let db = root.join("ladybug.db");
        let db_str = db.to_str().unwrap().to_string();

        let command = hold_store_lock(&db).expect("a CLI command takes the lock");
        assert!(
            proxy_should_wait_for_daemon(Some(&db_str)),
            "the proxy waits"
        );
        assert!(take_daemon_lock(&db).is_err(), "a daemon is refused");
        drop(command);
        assert!(
            becomes_false_soon(|| proxy_should_wait_for_daemon(Some(&db_str))),
            "free again once the command ends"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn lock_held_recovery_decision_preserves_no_duplicate_spawn() {
        assert_eq!(
            super::lock_held_recovery_action(true, false),
            super::LockHeldRecoveryAction::Wait
        );
        // Lock released while unhealthy: stop (no spawn) so we don't fight an
        // intentional shutdown/upgrade; next proxy start spawns if needed.
        assert_eq!(
            super::lock_held_recovery_action(false, false),
            super::LockHeldRecoveryAction::Stop
        );
        assert_eq!(
            super::lock_held_recovery_action(true, true),
            super::LockHeldRecoveryAction::Stop
        );
        assert_eq!(
            super::lock_held_recovery_action(false, true),
            super::LockHeldRecoveryAction::Stop
        );
    }

    #[test]
    fn a_lock_that_cannot_be_checked_counts_as_held() {
        let root =
            std::env::temp_dir().join(format!("ns-unreadable-lock-{}", uuid::Uuid::new_v4()));
        let db = root.join("ladybug.db");
        // A directory where the lock file belongs: it exists but cannot be locked.
        std::fs::create_dir_all(daemon_lock_path(&db)).unwrap();
        assert!(
            daemon_holds_lock(&db),
            "an unreadable lock is not a free one"
        );
        assert!(
            proxy_should_wait_for_daemon(db.to_str()),
            "the proxy waits instead of starting a second daemon"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_stale_lock_file_does_not_make_the_proxy_wait() {
        let root = std::env::temp_dir().join(format!("ns-stale-lock-{}", uuid::Uuid::new_v4()));
        let db = root.join("ladybug.db");
        let db_str = db.to_str().expect("temp path is utf-8");
        assert!(!proxy_should_wait_for_daemon(Some(db_str)), "no file");
        assert!(!proxy_should_wait_for_daemon(None), "no configured path");

        // A daemon that has exited leaves its lock file behind.
        drop(take_daemon_lock(&db).expect("take the lock"));
        assert!(
            daemon_lock_path(&db).exists(),
            "the file outlives its holder"
        );
        assert!(
            becomes_false_soon(|| proxy_should_wait_for_daemon(Some(db_str))),
            "a stale file must not be mistaken for a live daemon"
        );

        let held = take_daemon_lock(&db).expect("retake the lock");
        assert!(proxy_should_wait_for_daemon(Some(db_str)), "a live holder");
        drop(held);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn only_a_refusal_proves_no_daemon() {
        assert_eq!(classify_probe(false, true), DaemonProbe::Absent);
    }

    #[test]
    fn silence_is_not_reported_as_an_absent_daemon() {
        assert_eq!(classify_probe(false, false), DaemonProbe::Silent);
    }

    #[test]
    fn an_answered_probe_is_a_live_daemon() {
        assert_eq!(classify_probe(true, false), DaemonProbe::Responsive);
    }

    #[test]
    fn an_absolute_cli_path_under_the_working_directory_is_walked_relative() {
        let cwd = std::env::current_dir().expect("working directory");
        assert_eq!(cli_ingest_root(&cwd.join("src").to_string_lossy()), "src");
        assert_eq!(
            cli_ingest_root(&cwd.to_string_lossy()),
            cwd.to_string_lossy(),
            "the working directory itself stays absolute"
        );
        assert_eq!(cli_ingest_root("./src"), "./src");
    }

    #[test]
    fn a_daemon_that_holds_the_lock_but_is_silent_is_busy_not_gone() {
        assert!(daemon_busy(DaemonProbe::Silent, true));
        assert!(
            daemon_busy(DaemonProbe::Absent, true),
            "listener closed, still checkpointing"
        );
        assert!(
            !daemon_busy(DaemonProbe::Silent, false),
            "silence with no holder is no daemon"
        );
        assert!(
            !daemon_busy(DaemonProbe::Responsive, true),
            "an answering daemon is asked, not refused"
        );
    }

    /// Section 5.1: a verdict maps to 0/1; no verdict blocks only under
    /// --strict and passes (2) otherwise -- and 2 is what the hook tolerates.
    #[test]
    fn the_gate_exit_code_flips_only_under_strict() {
        assert_eq!(gate_exit_code(Some(true), false), 0);
        assert_eq!(gate_exit_code(Some(true), true), 0);
        assert_eq!(gate_exit_code(Some(false), false), 1);
        assert_eq!(
            gate_exit_code(Some(false), true),
            1,
            "a verdict never changes with the flag"
        );
        assert_eq!(
            gate_exit_code(None, false),
            2,
            "infra warns and lets the push through"
        );
        assert_eq!(
            gate_exit_code(None, true),
            1,
            "strict maps the infra failure to the one code the hook blocks on"
        );
    }

    // ── Task 4: one hook installer, honest SKIP_GATE ─────────────────────
    //
    // The five tests below pin the unified gate/hook enforcement chain:
    // `hooks install` writes the scaffolded hook text (the one the
    // task-setup payload ships) into the directory git actually runs
    // hooks from, SKIP_GATE skips only for exactly "1" in both of its
    // homes, and a missing gate binary is announced, never silent.

    /// Run git in `root`, isolated from the developer's own global/system
    /// config so a personal `core.hooksPath` cannot change what is
    /// asserted. Returns the command's output.
    #[cfg(unix)]
    fn t4_git(root: &std::path::Path, args: &[&str]) -> std::process::Output {
        std::process::Command::new("git")
            .args(args)
            .current_dir(root)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .output()
            .expect("git runs")
    }

    #[cfg(unix)]
    fn t4_git_ok(root: &std::path::Path, args: &[&str]) {
        let out = t4_git(root, args);
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// A fresh git repo in a temp dir, with a commit-ready identity.
    #[cfg(unix)]
    fn t4_repo(tag: &str) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!("ns-t4-{}-{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        t4_git_ok(&root, &["init", "-q", "-b", "main"]);
        t4_git_ok(&root, &["config", "user.email", "t4@example.invalid"]);
        t4_git_ok(&root, &["config", "user.name", "Task 4 Test"]);
        root
    }

    /// `t4_repo` plus a bare remote and one seed commit, ready to push.
    #[cfg(unix)]
    fn t4_repo_with_remote(tag: &str) -> std::path::PathBuf {
        let root = t4_repo(tag);
        let remote = root.join("remote.git");
        t4_git_ok(&root, &["init", "-q", "--bare", remote.to_str().unwrap()]);
        t4_git_ok(
            &root,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );
        std::fs::write(root.join("file.txt"), "task 4\n").unwrap();
        t4_git_ok(&root, &["add", "file.txt"]);
        t4_git_ok(&root, &["commit", "-q", "-m", "task 4 seed"]);
        root
    }

    /// A stub `neurostrata-mcp` whose exit code is STUB_GATE_EXIT; every
    /// gate invocation appends a line to the marker file, so a test can
    /// prove the hook actually ran the gate. `namespace resolve` answers
    /// `example-project`, as the real binary would.
    #[cfg(unix)]
    fn t4_stub_bin(root: &std::path::Path) -> (std::path::PathBuf, std::path::PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let bin = root.join("stub-bin");
        std::fs::create_dir_all(&bin).unwrap();
        let marker = root.join("gate-ran.marker");
        let stub = format!(
            "#!/bin/sh\nif [ \"$1\" = namespace ]; then echo example-project; exit 0; fi\necho ran >> \"{}\"\nexit ${{STUB_GATE_EXIT:-0}}\n",
            marker.display()
        );
        let stub_path = bin.join("neurostrata-mcp");
        std::fs::write(&stub_path, stub).unwrap();
        let mut perms = std::fs::metadata(&stub_path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&stub_path, perms).unwrap();
        (bin, marker)
    }

    /// Push `main` to origin with `path` as the push process's PATH.
    #[cfg(unix)]
    fn t4_push(
        root: &std::path::Path,
        path: &str,
        stub_gate_exit: Option<&str>,
    ) -> std::process::Output {
        let mut cmd = std::process::Command::new("git");
        cmd.args(["push", "origin", "main"])
            .current_dir(root)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("PATH", path);
        if let Some(code) = stub_gate_exit {
            cmd.env("STUB_GATE_EXIT", code);
        }
        cmd.output().expect("git push runs")
    }

    /// `t4_push` with `NEUROSTRATA_SKIP_GATE` set on the push process
    /// (the hook inherits it), or explicitly removed when `None`.
    #[cfg(unix)]
    fn t4_push_with_skip(
        root: &std::path::Path,
        path: &str,
        stub_gate_exit: Option<&str>,
        skip_gate: Option<&str>,
    ) -> std::process::Output {
        let mut cmd = std::process::Command::new("git");
        cmd.args(["push", "origin", "main"])
            .current_dir(root)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("PATH", path);
        if let Some(code) = stub_gate_exit {
            cmd.env("STUB_GATE_EXIT", code);
        }
        match skip_gate {
            Some(value) => {
                cmd.env("NEUROSTRATA_SKIP_GATE", value);
            }
            None => {
                cmd.env_remove("NEUROSTRATA_SKIP_GATE");
            }
        }
        cmd.output().expect("git push runs")
    }

    /// The CLI binary beside the test profile dir: check nextest/cargo binary
    /// env vars first, then resolve `<profile>/neurostrata-mcp` from either
    /// `<profile>/deps/<bin>` or Cargo's `<profile>/build/<pkg>/<hash>/out/<bin>`
    /// layout (including extracted nextest archives).
    #[cfg(unix)]
    fn t4_cli_binary() -> std::path::PathBuf {
        for key in [
            "NEXTEST_BIN_EXE_neurostrata-mcp",
            "CARGO_BIN_EXE_neurostrata-mcp",
        ] {
            if let Some(path) = std::env::var_os(key).map(std::path::PathBuf::from)
                && path.is_file()
            {
                return path;
            }
        }
        let exe = std::env::current_exe().expect("the test binary has a path");
        let profile = exe
            .ancestors()
            .skip(1)
            .find(|p| {
                matches!(
                    p.file_name().and_then(|n| n.to_str()),
                    Some("deps" | "build")
                )
            })
            .and_then(|p| p.parent())
            .or_else(|| exe.parent().and_then(|deps| deps.parent()))
            .expect("the CLI binary path derives from the test binary path");
        profile.join("neurostrata-mcp")
    }

    /// A plain `cargo test` builds the test harness, not the CLI bin; CI builds
    /// the bin first. Build it on demand here, then let the caller skip with a
    /// clear message if the toolchain cannot produce it.
    #[cfg(unix)]
    fn t4_ensure_cli_binary() -> Option<std::path::PathBuf> {
        let bin = t4_cli_binary();
        if bin.is_file() {
            return Some(bin);
        }
        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
        let built = std::process::Command::new(cargo)
            .args(["build", "--bin", "neurostrata-mcp"])
            .status();
        match built {
            Ok(status) if status.success() && bin.is_file() => Some(bin),
            _ => None,
        }
    }

    /// Task 4, Step 1: with `core.hooksPath` set, `hooks install` writes
    /// the hook there — and git actually runs it from there on push; with
    /// it unset, the hook lands in `.git/hooks`.
    #[cfg(unix)]
    #[test]
    fn hooks_install_honors_hooks_path() {
        let root = t4_repo_with_remote("hookspath");
        t4_git_ok(&root, &["config", "core.hooksPath", ".githooks"]);
        let target = install_pre_push_hook(&root, false).expect("install succeeds");
        assert_eq!(target, root.join(".githooks").join("pre-push"));
        assert!(target.is_file(), "the hook lands where git looks for it");
        assert!(
            !root.join(".git").join("hooks").join("pre-push").exists(),
            "with core.hooksPath set, .git/hooks is not git's hooks dir"
        );

        // git runs the installed hook on push: a failing stub gate
        // blocks the push (and leaves its marker); a passing one lets
        // the same push through.
        let (stub_bin, marker) = t4_stub_bin(&root);
        let path = format!("{}:/usr/bin:/bin", stub_bin.display());
        let blocked = t4_push(&root, &path, Some("1"));
        assert!(
            !blocked.status.success(),
            "a failing gate must fail the push: {}",
            String::from_utf8_lossy(&blocked.stderr)
        );
        assert!(marker.exists(), "the hook ran the gate on push");
        assert!(
            String::from_utf8_lossy(&blocked.stderr).contains("Push blocked"),
            "the hook's verdict reaches the pusher: {}",
            String::from_utf8_lossy(&blocked.stderr)
        );
        let clean = t4_push(&root, &path, Some("0"));
        assert!(
            clean.status.success(),
            "a passing gate lets the push through: {}",
            String::from_utf8_lossy(&clean.stderr)
        );
        let _ = std::fs::remove_dir_all(&root);

        // Unset: the default .git/hooks. (Skipped where the ambient
        // config already sets a hooksPath — git_hooks_dir would be
        // right to honor it, exactly as the installer honors it.)
        let root = t4_repo("hooksdefault");
        let ambient = std::process::Command::new("git")
            .args(["config", "--get", "core.hooksPath"])
            .current_dir(&root)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if !ambient {
            let target = install_pre_push_hook(&root, false).expect("install succeeds");
            assert_eq!(target, root.join(".git").join("hooks").join("pre-push"));
            assert!(target.is_file());
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Task 4, Step 1: the installed bytes ARE the scaffolded hook — the
    /// text the task-setup payload ships — in both install locations.
    #[cfg(unix)]
    #[test]
    fn installed_hook_is_the_scaffolded_one() {
        use std::os::unix::fs::PermissionsExt;
        for (tag, hooks_path) in [("bytes-default", None), ("bytes-custom", Some(".githooks"))] {
            let root = t4_repo(tag);
            if let Some(hp) = hooks_path {
                t4_git_ok(&root, &["config", "core.hooksPath", hp]);
            }
            let target = install_pre_push_hook(&root, false).expect("install succeeds");
            let bytes = std::fs::read(&target).unwrap();
            assert_eq!(
                bytes,
                crate::task::SCAFFOLDED_PRE_PUSH_HOOK.as_bytes(),
                "hooks install must write the scaffolded hook text byte for byte ({})",
                tag
            );
            let mode = std::fs::metadata(&target).unwrap().permissions().mode();
            assert!(
                mode & 0o111 != 0,
                "the installed hook is executable ({})",
                tag
            );
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    /// Task 4, Step 1: SKIP_GATE has ONE definition in both homes — the
    /// gate CLI's predicate and the installed hook's shell test: only the
    /// exact value "1" skips; "0", "false", "yes", and empty all run the
    /// gate. (That the CLI *logs* the skip — stderr plus its stdout
    /// report line — is pinned behaviorally by
    /// `gate_cli_skip_is_logged_to_stderr_and_report`; the hook's legs
    /// through real pushes by `skip_gate_hook_legs_on_real_pushes`.)
    #[test]
    fn skip_gate_only_exactly_one() {
        assert!(!skip_gate_value_skips(None), "unset runs the gate");
        assert!(!skip_gate_value_skips(Some("")), "empty runs the gate");
        assert!(!skip_gate_value_skips(Some("0")), "\"0\" runs the gate");
        assert!(
            !skip_gate_value_skips(Some("false")),
            "\"false\" runs the gate"
        );
        assert!(!skip_gate_value_skips(Some("yes")), "\"yes\" runs the gate");
        assert!(!skip_gate_value_skips(Some("01")), "\"01\" is not \"1\"");
        assert!(
            !skip_gate_value_skips(Some(" 1")),
            "whitespace is not trimmed into a skip"
        );
        assert!(skip_gate_value_skips(Some("1")), "exactly \"1\" skips");

        let hook = crate::task::SCAFFOLDED_PRE_PUSH_HOOK;
        assert!(
            hook.contains("[ \"$NEUROSTRATA_SKIP_GATE\" = \"1\" ]"),
            "the hook's skip test is the exact-match form"
        );
        assert!(
            !hook.contains("[ -n \"$NEUROSTRATA_SKIP_GATE\" ]"),
            "the hook must not skip on any non-empty value"
        );
    }

    /// Task 4 fix round (I-1): the CLI half of the skip contract, pinned
    /// behaviorally against the real binary. With
    /// `NEUROSTRATA_SKIP_GATE=1` the gate arm logs the skip to stderr AND
    /// prints it in its stdout report, exiting before any store work;
    /// with "yes" it does neither — the gate actually runs (against the
    /// fresh default store under the isolated HOME it reports clean, or
    /// refuses *as a gate*, never as a skip).
    #[cfg(unix)]
    #[test]
    fn gate_cli_skip_is_logged_to_stderr_and_report() {
        let Some(bin) = t4_ensure_cli_binary() else {
            eprintln!(
                "skipping: the CLI binary is not built at {} and `cargo build --bin neurostrata-mcp` failed",
                t4_cli_binary().display()
            );
            return;
        };
        assert!(
            bin.is_file(),
            "cargo test builds the CLI binary at {}",
            bin.display()
        );
        let home = std::env::temp_dir().join(format!("ns-t4-clihome-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();

        let run_gate = |skip: &str| {
            std::process::Command::new(&bin)
                .args(["task", "gate", "t4cli"])
                .current_dir(&home)
                .env("HOME", &home)
                .env("NEUROSTRATA_SKIP_GATE", skip)
                .output()
                .expect("the CLI runs")
        };

        let skipped = run_gate("1");
        assert!(
            skipped.status.success(),
            "a skipped gate exits cleanly: {}",
            String::from_utf8_lossy(&skipped.stderr)
        );
        assert!(
            String::from_utf8_lossy(&skipped.stderr).contains(
                "[neurostrata:gate] NEUROSTRATA_SKIP_GATE=1 is set; skipping the gate for 't4cli'."
            ),
            "the skip is logged to stderr: {}",
            String::from_utf8_lossy(&skipped.stderr)
        );
        assert!(
            String::from_utf8_lossy(&skipped.stdout)
                .contains("Task gate: skipped in 't4cli' (NEUROSTRATA_SKIP_GATE=1)."),
            "the skip appears in the stdout gate report: {}",
            String::from_utf8_lossy(&skipped.stdout)
        );

        let ran = run_gate("yes");
        assert!(
            !String::from_utf8_lossy(&ran.stderr).contains("skipping the gate"),
            "SKIP_GATE=yes must not take the skip branch: {}",
            String::from_utf8_lossy(&ran.stderr)
        );
        assert!(
            !String::from_utf8_lossy(&ran.stdout).contains("Task gate: skipped"),
            "SKIP_GATE=yes must not report a skip: {}",
            String::from_utf8_lossy(&ran.stdout)
        );
        assert!(
            String::from_utf8_lossy(&ran.stdout).contains("Task gate: clean in 't4cli'.")
                || String::from_utf8_lossy(&ran.stderr)
                    .contains("[neurostrata:gate] the task gate could not run for 't4cli'"),
            "the gate actually ran (reported, or refused as a gate): stdout={} stderr={}",
            String::from_utf8_lossy(&ran.stdout),
            String::from_utf8_lossy(&ran.stderr)
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    /// Task 4 fix round (I-1): the hook half of the skip contract,
    /// driven through real pushes. Only exactly "1" skips — announced on
    /// stderr, gate not run; "yes" is not a skip: the gate runs and its
    /// verdict governs the push.
    #[cfg(unix)]
    #[test]
    fn skip_gate_hook_legs_on_real_pushes() {
        let root = t4_repo_with_remote("skiplegs");
        install_pre_push_hook(&root, false).expect("install succeeds");
        let (stub_bin, marker) = t4_stub_bin(&root);
        let path = format!("{}:/usr/bin:/bin", stub_bin.display());

        // "yes" is not a skip: the gate runs, and its failing verdict
        // blocks the push.
        let ran = t4_push_with_skip(&root, &path, Some("1"), Some("yes"));
        assert!(
            !ran.status.success(),
            "SKIP_GATE=yes must not skip: the failing gate blocks the push: {}",
            String::from_utf8_lossy(&ran.stderr)
        );
        assert!(marker.exists(), "the gate ran under SKIP_GATE=yes");
        std::fs::remove_file(&marker).unwrap();

        // Exactly "1" skips: the push proceeds despite the failing gate,
        // the gate never runs, and the skip is announced on stderr.
        let skipped = t4_push_with_skip(&root, &path, Some("1"), Some("1"));
        assert!(
            skipped.status.success(),
            "SKIP_GATE=1 skips the gate, so the push proceeds: {}",
            String::from_utf8_lossy(&skipped.stderr)
        );
        assert!(!marker.exists(), "the gate did not run under SKIP_GATE=1");
        assert!(
            String::from_utf8_lossy(&skipped.stderr)
                .contains("NeuroStrata task gate: skipped (NEUROSTRATA_SKIP_GATE=1)"),
            "the hook announces its skip, never silent: {}",
            String::from_utf8_lossy(&skipped.stderr)
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Task 4, Step 1: the installed hook, when `neurostrata-mcp` is not
    /// on PATH, announces that the gate did NOT run and lets the push
    /// proceed — never the old silent `exit 0`.
    #[cfg(unix)]
    #[test]
    fn missing_binary_warns_loudly() {
        let root = t4_repo_with_remote("nobinary");
        install_pre_push_hook(&root, false).expect("install succeeds");
        // A PATH with git but no neurostrata-mcp anywhere on it.
        let out = t4_push(&root, "/usr/bin:/bin", None);
        assert!(
            !out.status.success(),
            "a missing gate binary must block the push: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            String::from_utf8_lossy(&out.stderr)
                .contains("error: neurostrata-mcp not found — gate NOT run for this push"),
            "the missing binary is announced, never silent: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Task 4 fix round (F5): a gate that exits 2 — could-not-check,
    /// never a verdict (under --strict the gate CLI itself exits only 0
    /// or 1, so a 2 means the binary that answered was stale, foreign,
    /// or died before reporting) — is announced on stderr, and the push
    /// still proceeds. Before the fix round this was the one silent
    /// pass left in the hook's own paths.
    #[cfg(unix)]
    #[test]
    fn gate_exit_two_is_announced_and_blocks() {
        let root = t4_repo_with_remote("exittwo");
        install_pre_push_hook(&root, false).expect("install succeeds");
        let (stub_bin, marker) = t4_stub_bin(&root);
        let path = format!("{}:/usr/bin:/bin", stub_bin.display());
        let out = t4_push(&root, &path, Some("2"));
        assert!(
            !out.status.success(),
            "an exit 2 now blocks the push: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(marker.exists(), "the gate was invoked");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains(
                "error: neurostrata-mcp task gate exited 2 — the gate could NOT run for this push"
            ),
            "the could-not-run is announced, never silent: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Task 4, Step 1: the parallel PRE_PUSH_HOOK const is removed by
    /// this task; the scaffolded hook (the surviving text) must carry
    /// every behavior the const had, so the removal loses nothing. The
    /// list below is the const's complete behavior inventory at the Task
    /// 4 branch point. Two const behaviors are deliberately NOT in it —
    /// they are the defects this task removes, replaced and pinned by
    /// their own tests: silent exit when the binary is missing (now the
    /// loud warning, `missing_binary_warns_loudly`) and skip on any
    /// non-empty SKIP_GATE (now exactly "1", `skip_gate_only_exactly_one`).
    /// Everything else must be present in the scaffold verbatim.
    #[test]
    fn const_and_scaffold_diff_is_empty_or_ported() {
        let hook = crate::task::SCAFFOLDED_PRE_PUSH_HOOK;
        assert!(
            hook.starts_with("#!/bin/bash\n"),
            "the scaffold starts with the bash shebang, as the removed const did"
        );
        for behavior in [
            "command -v neurostrata-mcp",
            "PUSH_REFS=$(cat)",
            "FOLDER_NAMESPACE=$(basename \"$(git rev-parse --show-toplevel)\")",
            "PUSHED_NAMESPACES=$(printf '%s\\n' \"$PUSH_REFS\" | neurostrata-mcp namespace resolve --pushed) || {",
            "echo \"error: neurostrata-mcp namespace resolve --pushed failed — gate NOT run for this push\" >&2",
            "(neurostrata-mcp is too old for this hook; upgrade it)",
            "GATE_NAMESPACES=(\"$FOLDER_NAMESPACE\")",
            "done <<< \"$PUSHED_NAMESPACES\"",
            "neurostrata-mcp task gate \"$@\" --strict",
            "run_gate \"$GATE_NAMESPACE\"",
            "code=$?",
            "if [ $code -eq 1 ]; then",
            "echo \"Push blocked: resolve the tasks above\" >&2",
            "exit 1",
            "if [ $code -ne 0 ]; then",
            "echo \"error: neurostrata-mcp task gate exited $code — the gate could NOT run for this push\" >&2",
            "exit 1",
        ] {
            assert!(
                hook.contains(behavior),
                "behavior the removed const had is missing from the scaffold: {}",
                behavior
            );
        }
        // Fail-closed: any gate exit other than 0 blocks the push, including
        // a 2 from a stale, foreign, or dying binary. The announcement
        // branch must say so and must exit 1.
        let two_branch = hook
            .split("if [ $code -ne 0 ]; then")
            .nth(1)
            .expect("the gate-failure announcement branch exists")
            .split("fi")
            .next()
            .unwrap();
        assert!(
            two_branch.contains("gate could NOT run for this push"),
            "a non-zero gate exit is announced as a could-not-run, never silent"
        );
        assert!(
            two_branch.contains("exit 1"),
            "a non-zero gate exit blocks the push"
        );
    }

    #[test]
    fn the_gate_and_hook_commands_parse_with_their_flags() {
        let cli =
            Cli::try_parse_from(["neurostrata-mcp", "task", "gate", "NeuroStrata", "--strict"])
                .expect("task gate parses");
        match cli.command {
            Some(Commands::Task {
                action:
                    TaskCommands::Gate {
                        namespace,
                        strict,
                        self_test,
                        ..
                    },
            }) => {
                assert_eq!(namespace, "NeuroStrata");
                assert!(strict);
                assert!(!self_test, "--self-test is not set in this invocation");
            }
            other => panic!("expected Task/Gate, got {:?}", other),
        }

        let cli = Cli::try_parse_from([
            "neurostrata-mcp",
            "task",
            "gate",
            "NeuroStrata",
            "--self-test",
        ])
        .expect("task gate --self-test parses");
        match cli.command {
            Some(Commands::Task {
                action:
                    TaskCommands::Gate {
                        namespace,
                        strict,
                        self_test,
                        ..
                    },
            }) => {
                assert_eq!(namespace, "NeuroStrata");
                assert!(!strict);
                assert!(self_test);
            }
            other => panic!("expected Task/Gate with --self-test, got {:?}", other),
        }

        let cli = Cli::try_parse_from(["neurostrata-mcp", "task", "validate", "MyProj"])
            .expect("task validate parses");
        match cli.command {
            Some(Commands::Task {
                action: TaskCommands::Validate { namespace },
            }) => assert_eq!(namespace, "MyProj"),
            other => panic!("expected Task/Validate, got {:?}", other),
        }

        let cli = Cli::try_parse_from([
            "neurostrata-mcp",
            "task",
            "import",
            "MyProj",
            "--from-beads",
            ".beads/issues.jsonl",
        ])
        .expect("task import parses");
        match cli.command {
            Some(Commands::Task {
                action:
                    TaskCommands::Import {
                        namespace,
                        from_beads,
                    },
            }) => {
                assert_eq!(namespace, "MyProj");
                assert_eq!(from_beads, ".beads/issues.jsonl");
            }
            other => panic!("expected Task/Import, got {:?}", other),
        }

        let cli = Cli::try_parse_from(["neurostrata-mcp", "doctor", "--namespace", "MyProj"])
            .expect("doctor parses");
        match cli.command {
            Some(Commands::Doctor { namespace }) => {
                assert_eq!(namespace.as_deref(), Some("MyProj"))
            }
            other => panic!("expected Doctor, got {:?}", other),
        }
        let cli =
            Cli::try_parse_from(["neurostrata-mcp", "doctor"]).expect("doctor parses unscoped");
        match cli.command {
            Some(Commands::Doctor { namespace }) => assert!(namespace.is_none()),
            other => panic!("expected Doctor, got {:?}", other),
        }

        let cli = Cli::try_parse_from(["neurostrata-mcp", "hooks", "install", "--force"])
            .expect("hooks install parses");
        match cli.command {
            Some(Commands::Hooks {
                action: HooksCommands::Install { force, namespace },
            }) => {
                assert!(force);
                assert_eq!(namespace, None);
            }
            other => panic!("expected Hooks/Install, got {:?}", other),
        }

        // The flag stays optional: plain `hooks install` is the common case.
        let cli = Cli::try_parse_from(["neurostrata-mcp", "hooks", "install"])
            .expect("hooks install parses bare");
        match cli.command {
            Some(Commands::Hooks {
                action: HooksCommands::Install { force, .. },
            }) => assert!(!force),
            other => panic!("expected Hooks/Install, got {:?}", other),
        }

        let cli = Cli::try_parse_from([
            "neurostrata-mcp",
            "hooks",
            "install",
            "--namespace",
            "example-project",
        ])
        .expect("hooks install parses --namespace");
        match cli.command {
            Some(Commands::Hooks {
                action: HooksCommands::Install { namespace, .. },
            }) => assert_eq!(namespace.as_deref(), Some("example-project")),
            other => panic!("expected Hooks/Install, got {:?}", other),
        }
    }

    #[test]
    fn root_set_command_parses() {
        let cli = Cli::try_parse_from([
            "neurostrata-mcp",
            "root",
            "set",
            "some/dir",
            "--namespace",
            "example-project",
            "--source-id",
            "example-src",
            "--replace",
            "--force",
        ])
        .expect("parses");
        match cli.command {
            Some(Commands::Root { action }) => assert_eq!(
                action,
                RootCommands::Set {
                    dir: "some/dir".into(),
                    namespace: "example-project".to_string(),
                    source_id: Some("example-src".to_string()),
                    replace: true,
                    force: true,
                }
            ),
            other => panic!("expected Root/Set, got {:?}", other),
        }
        assert!(Cli::try_parse_from(["neurostrata-mcp", "root", "set", "some/dir"]).is_err());
    }

    #[test]
    fn root_show_command_parses() {
        let cli = Cli::try_parse_from(["neurostrata-mcp", "root", "show"]).expect("parses bare");
        match cli.command {
            Some(Commands::Root { action }) => assert_eq!(action, RootCommands::Show { dir: None }),
            other => panic!("expected Root/Show, got {:?}", other),
        }
        let cli = Cli::try_parse_from(["neurostrata-mcp", "root", "show", "some/dir"])
            .expect("parses with a dir");
        match cli.command {
            Some(Commands::Root { action }) => {
                assert_eq!(
                    action,
                    RootCommands::Show {
                        dir: Some("some/dir".into())
                    }
                )
            }
            other => panic!("expected Root/Show, got {:?}", other),
        }
    }

    #[test]
    fn root_show_bindings_missing_config_is_none_unreadable_is_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.json");
        assert_eq!(
            root_show_bindings_from(&path),
            Ok(std::collections::HashMap::new())
        );
        std::fs::write(&path, b"{ not json").unwrap();
        let err = root_show_bindings_from(&path).unwrap_err();
        assert!(err.contains(&path.display().to_string()), "{err}");
    }

    #[test]
    fn laya_anchor_missing_config_uses_shipped_default_and_invalid_config_fails() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.json");
        assert_eq!(
            laya_trust_anchor_from(&path).unwrap(),
            crate::judgment::laya_onnx::LayaTrustAnchor::default()
        );
        std::fs::write(&path, b"{ not json").unwrap();
        assert!(
            laya_trust_anchor_from(&path).is_err(),
            "a present but malformed config fails closed"
        );
        // A present config that pins an unusable anchor still fails closed.
        std::fs::write(
            &path,
            r#"{"db_path":"test.db","deduplication":{"laya_model_sha256":"not-a-sha"}}"#,
        )
        .unwrap();
        let err = laya_trust_anchor_from(&path).unwrap_err().to_string();
        assert!(err.contains("model_sha256"), "{err}");
    }

    #[test]
    fn root_audit_command_parses() {
        let cli = Cli::try_parse_from(["neurostrata-mcp", "root", "audit"]).expect("parses bare");
        match cli.command {
            Some(Commands::Root { action }) => assert_eq!(
                action,
                RootCommands::Audit {
                    dir: None,
                    namespace: None,
                    for_root: None,
                    json: false
                }
            ),
            other => panic!("expected Root/Audit, got {:?}", other),
        }
        let cli = Cli::try_parse_from([
            "neurostrata-mcp",
            "root",
            "audit",
            "some/dir",
            "--namespace",
            "example-project",
            "--json",
        ])
        .expect("parses with a dir, a namespace and --json");
        match cli.command {
            Some(Commands::Root { action }) => assert_eq!(
                action,
                RootCommands::Audit {
                    dir: Some("some/dir".into()),
                    namespace: Some("example-project".to_string()),
                    for_root: None,
                    json: true,
                }
            ),
            other => panic!("expected Root/Audit, got {:?}", other),
        }
        let cli = Cli::try_parse_from(["neurostrata-mcp", "root", "audit", "--for-root", "/repo"])
            .expect("parses --for-root");
        match cli.command {
            Some(Commands::Root { action }) => assert_eq!(
                action,
                RootCommands::Audit {
                    dir: None,
                    namespace: None,
                    for_root: Some("/repo".into()),
                    json: false
                }
            ),
            other => panic!("expected Root/Audit, got {:?}", other),
        }
    }

    #[test]
    fn the_namespace_resolve_command_parses() {
        let cli =
            Cli::try_parse_from(["neurostrata-mcp", "namespace", "resolve"]).expect("parses bare");
        match cli.command {
            Some(Commands::Namespace { action }) => {
                assert_eq!(
                    action,
                    NamespaceCommands::Resolve {
                        dir: None,
                        pushed: false
                    }
                )
            }
            other => panic!("expected Namespace/Resolve, got {:?}", other),
        }
        let cli = Cli::try_parse_from(["neurostrata-mcp", "namespace", "resolve", "some/dir"])
            .expect("parses with a dir");
        match cli.command {
            Some(Commands::Namespace { action }) => {
                assert_eq!(
                    action,
                    NamespaceCommands::Resolve {
                        dir: Some("some/dir".into()),
                        pushed: false
                    }
                )
            }
            other => panic!("expected Namespace/Resolve, got {:?}", other),
        }
        let cli = Cli::try_parse_from(["neurostrata-mcp", "namespace", "resolve", "--pushed"])
            .expect("parses --pushed");
        match cli.command {
            Some(Commands::Namespace { action }) => {
                assert_eq!(
                    action,
                    NamespaceCommands::Resolve {
                        dir: None,
                        pushed: true
                    }
                )
            }
            other => panic!("expected Namespace/Resolve, got {:?}", other),
        }
    }

    /// Task 7's operator surface: both commands exist as spelled here, and
    /// `archive` takes the namespace and the id in the order the tool surface
    /// names them -- a swapped pair would archive a row that does not exist
    /// and report only "no memory with that id".
    #[test]
    fn the_archive_and_bus_metrics_commands_parse() {
        let cli = Cli::try_parse_from(["neurostrata-mcp", "bus-metrics"])
            .expect("bus-metrics takes no arguments");
        assert!(
            matches!(cli.command, Some(Commands::BusMetrics)),
            "bus-metrics takes no arguments: {:?}",
            cli.command
        );

        let cli = Cli::try_parse_from(["neurostrata-mcp", "archive", "MyProj", "mem-1"])
            .expect("archive takes a namespace and an id");
        match cli.command {
            Some(Commands::Archive { namespace, id }) => {
                assert_eq!(namespace, "MyProj");
                assert_eq!(id, "mem-1");
            }
            other => panic!("expected Archive, got {:?}", other),
        }

        assert!(
            Cli::try_parse_from(["neurostrata-mcp", "archive", "MyProj"]).is_err(),
            "an archive with no id names nothing to archive"
        );
    }

    /// The CLI archive path has no request scope, so it must run as the
    /// trusted local principal the config names -- otherwise a visible_to row
    /// its principal may write is refused as `anonymous`. Strict ReBAC still
    /// wins: it forces `anonymous`, and the same row is then refused.
    #[tokio::test]
    async fn cli_archive_runs_as_the_configured_principal_and_strict_rebac_still_denies() {
        let _lock = crate::rebac::ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _principal = crate::rebac::tests::EnvGuard::set("NEUROSTRATA_PRINCIPAL", "alice");
        let _strict = crate::rebac::tests::EnvGuard::unset("NEUROSTRATA_STRICT_REBAC");

        let store: Arc<dyn VectorStore> = Arc::new(crate::guard::testkit::MockStore::new());
        for id in ["row-1", "row-2"] {
            store
                .upsert(
                    "probe",
                    id,
                    vec![0.1, 0.2, 0.3, 0.4],
                    crate::traits::MemoryPayload {
                        content: format!("restricted row {id}"),
                        user_id: "owner-user".to_string(),
                        memory_type: "rule".to_string(),
                        agent_name: None,
                        location: String::new(),
                        location_lines: String::new(),
                        metadata: serde_json::json!({
                            "visible_to": [{ "principal": "alice", "role": "editor" }]
                        }),
                    },
                )
                .await
                .unwrap();
        }

        let outcome = archive_from_cli("probe", "row-1", store.clone()).await;
        assert!(
            outcome.is_archived(),
            "the configured principal may archive its own visible_to row: {outcome:?}"
        );

        let _strict_mode = crate::rebac::tests::EnvGuard::set("NEUROSTRATA_STRICT_REBAC", "1");
        let outcome = archive_from_cli("probe", "row-2", store.clone()).await;
        assert_eq!(
            outcome.to_string(),
            "No memory with id row-2 in namespace probe.",
            "strict REBAC forces anonymous, which may not write the row"
        );
    }

    /// The SynapticMesh surface parses under its brand and its alias, and
    /// `init` carries every field the spec's onboarding needs. A rename that
    /// silently drops the alias orphans teammate docs the same way a tool
    /// rename orphans client wiring.
    #[test]
    fn the_synaptic_mesh_commands_parse_under_brand_and_alias() {
        let cli = Cli::try_parse_from([
            "neurostrata-mcp",
            "synaptic-mesh",
            "init",
            "platform-team",
            "--namespace",
            "proj-a",
            "--namespace",
            "proj-b",
            "--remote",
            "git@example:mesh.git",
        ])
        .expect("synaptic-mesh init with flags");
        match cli.command {
            Some(Commands::SynapticMesh {
                action:
                    crate::synaptic_mesh::SynapticMeshCommands::Init {
                        name,
                        namespace,
                        remote,
                    },
            }) => {
                assert_eq!(name, "platform-team");
                assert_eq!(namespace, vec!["proj-a".to_string(), "proj-b".to_string()]);
                assert_eq!(remote.as_deref(), Some("git@example:mesh.git"));
            }
            other => panic!("expected SynapticMesh/Init, got {:?}", other),
        }

        // The documented short alias must resolve to the same command.
        let cli = Cli::try_parse_from(["neurostrata-mcp", "mesh", "status"])
            .expect("mesh status parses via the short alias");
        assert!(
            matches!(
                cli.command,
                Some(Commands::SynapticMesh {
                    action: crate::synaptic_mesh::SynapticMeshCommands::Status
                })
            ),
            "alias broken: {:?}",
            cli.command
        );
    }

    #[test]
    fn the_action_commands_parse() {
        let def = Cli::try_parse_from([
            "neurostrata-mcp",
            "action",
            "define",
            "MyProj",
            r#"{"slug":"s","title":"t","description":"d","required_role":"editor","parameters":[],"submission_criteria":[],"effects":[]}"#,
        ])
        .expect("action define parses");
        assert!(matches!(
            def.command,
            Some(Commands::Action {
                action: ActionCommands::Define { .. }
            })
        ));

        let val = Cli::try_parse_from([
            "neurostrata-mcp",
            "action",
            "validate",
            "MyProj",
            "recalibrate-loop",
            "--params",
            r#"{"twin_id":"loop-a"}"#,
        ])
        .expect("action validate parses");
        assert!(matches!(
            val.command,
            Some(Commands::Action {
                action: ActionCommands::Validate { .. }
            })
        ));

        let app = Cli::try_parse_from([
            "neurostrata-mcp",
            "action",
            "apply",
            "MyProj",
            "recalibrate-loop",
            "--params",
            r#"{"twin_id":"loop-a"}"#,
            "--principal",
            "alice",
        ])
        .expect("action apply parses");
        assert!(matches!(
            app.command,
            Some(Commands::Action {
                action: ActionCommands::Apply { .. }
            })
        ));

        let rev = Cli::try_parse_from([
            "neurostrata-mcp",
            "action",
            "revert",
            "MyProj",
            "rec-123",
            "--force",
        ])
        .expect("action revert parses");
        match rev.command {
            Some(Commands::Action {
                action:
                    ActionCommands::Revert {
                        namespace,
                        receipt_id,
                        force,
                        ..
                    },
            }) => {
                assert_eq!(namespace, "MyProj");
                assert_eq!(receipt_id, "rec-123");
                assert!(force);
            }
            other => panic!("expected Action::Revert, got {:?}", other),
        }

        // The caller's session reaches the request, for the holder check.
        for args in [
            vec![
                "action",
                "apply",
                "MyProj",
                "pause",
                "--session-id",
                "ses_a",
            ],
            vec![
                "action",
                "validate",
                "MyProj",
                "pause",
                "--session-id",
                "ses_a",
            ],
            vec![
                "action",
                "revert",
                "MyProj",
                "rec-1",
                "--session-id",
                "ses_a",
            ],
        ] {
            let cli = Cli::try_parse_from(std::iter::once("neurostrata-mcp").chain(args.clone()))
                .expect("action parses");
            let Some(Commands::Action { action }) = cli.command else {
                panic!("expected Action for {args:?}");
            };
            let body = action_command_to_json(&action).unwrap();
            assert_eq!(body["session_id"], "ses_a", "{args:?}: {body}");
        }
        for args in [
            vec![
                "scenario",
                "apply-action",
                "MyProj",
                "sc-1",
                "pause",
                "--session-id",
                "ses_a",
            ],
            vec![
                "scenario",
                "commit",
                "MyProj",
                "sc-1",
                "--session-id",
                "ses_a",
            ],
        ] {
            let cli = Cli::try_parse_from(std::iter::once("neurostrata-mcp").chain(args.clone()))
                .expect("scenario parses");
            let Some(Commands::Scenario { scenario }) = cli.command else {
                panic!("expected Scenario for {args:?}");
            };
            let body = scenario_command_to_json(&scenario).unwrap();
            assert_eq!(body["session_id"], "ses_a", "{args:?}: {body}");
        }

        let log = Cli::try_parse_from([
            "neurostrata-mcp",
            "action",
            "log",
            "MyProj",
            "--limit",
            "25",
        ])
        .expect("action log parses");
        match log.command {
            Some(Commands::Action {
                action:
                    ActionCommands::Log {
                        namespace, limit, ..
                    },
            }) => {
                assert_eq!(namespace, "MyProj");
                assert_eq!(limit, 25);
            }
            other => panic!("expected Action::Log, got {:?}", other),
        }

        let tax_adv = Cli::try_parse_from([
            "neurostrata-mcp",
            "taxonomy",
            "advise",
            "NeuroStrata",
            "--query",
            "top 5 improvements",
            "--top-k",
            "5",
        ])
        .expect("taxonomy advise parses");
        match tax_adv.command {
            Some(Commands::Taxonomy {
                taxonomy:
                    TaxonomyCommands::Advise {
                        namespace,
                        query,
                        top_k,
                        ..
                    },
            }) => {
                assert_eq!(namespace, "NeuroStrata");
                assert_eq!(query.as_deref(), Some("top 5 improvements"));
                assert_eq!(top_k, 5);
            }
            other => panic!("expected Taxonomy::Advise, got {:?}", other),
        }
    }

    #[test]
    fn the_scenario_commands_parse() {
        let create = Cli::try_parse_from([
            "neurostrata-mcp",
            "scenario",
            "create",
            "MyProj",
            "--scenario-id",
            "scen-1",
            "--title",
            "Cooling loop sandbox",
        ])
        .expect("scenario create parses");
        assert!(matches!(
            create.command,
            Some(Commands::Scenario {
                scenario: ScenarioCommands::Create { .. }
            })
        ));

        let eval = Cli::try_parse_from([
            "neurostrata-mcp",
            "scenario",
            "eval",
            "MyProj",
            "scen-1",
            "ASK { ?s a ns:TwinState }",
        ])
        .expect("scenario eval parses");
        assert!(matches!(
            eval.command,
            Some(Commands::Scenario {
                scenario: ScenarioCommands::Eval { .. }
            })
        ));

        let diff = Cli::try_parse_from([
            "neurostrata-mcp",
            "scenario",
            "diff",
            "MyProj",
            "scen-1",
            "--compare-to",
            "scen-2",
        ])
        .expect("scenario diff parses");
        assert!(matches!(
            diff.command,
            Some(Commands::Scenario {
                scenario: ScenarioCommands::Diff { .. }
            })
        ));

        let ov = Cli::try_parse_from([
            "neurostrata-mcp",
            "object-view",
            "MyProj",
            "loop-a",
            "--principal",
            "bob",
        ])
        .expect("object-view parses");
        assert!(matches!(ov.command, Some(Commands::ObjectView { .. })));

        let loc = Cli::try_parse_from([
            "neurostrata-mcp",
            "locate",
            "MyProj",
            "check_caller_path",
            "--max-locations",
            "5",
        ])
        .expect("locate parses");
        assert!(matches!(loc.command, Some(Commands::Locate { .. })));

        let dt = Cli::try_parse_from([
            "neurostrata-mcp",
            "diff-tour",
            "MyProj",
            "--max-blast-radius-callers",
            "10",
        ])
        .expect("diff-tour parses");
        assert!(matches!(dt.command, Some(Commands::DiffTour { .. })));

        let ins = Cli::try_parse_from(["neurostrata-mcp", "insights", "MyProj", "snapshot"])
            .expect("insights parses");
        assert!(matches!(ins.command, Some(Commands::Insights { .. })));
    }

    /// Step 4's contract, both halves: with a daemon answering, stdout is that
    /// daemon's `BusMetrics` JSON and nothing else -- it is what an operator
    /// pipes into `jq` -- and the command exits 0.
    ///
    /// The stub answers with the shared handler's own bytes, so this also holds
    /// the CLI and the route to one body rather than two shapes.
    #[tokio::test(flavor = "multi_thread")]
    async fn bus_metrics_prints_the_daemons_json_and_exits_zero() {
        let bus = Arc::new(crate::events::ThalamicBus::new(32));
        bus.emit(
            crate::events::ThalamicPulse::Archived {
                id: "m1".to_string(),
                namespace: "cli-bus-metrics".to_string(),
            },
            &crate::events::RecursionToken::root(),
        );
        let body = crate::handlers::handle_bus_metrics(bus).await;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let expected = body.clone();
        let stub = tokio::spawn(async move {
            let app = axum::Router::new().route(
                "/bus/metrics",
                axum::routing::post(move || {
                    let body = expected.clone();
                    async move { body }
                }),
            );
            axum::serve(listener, app).await.unwrap();
        });

        let mut out: Vec<u8> = Vec::new();
        let mut err: Vec<u8> = Vec::new();
        let code = run_bus_metrics(true, &addr, &mut out, &mut err)
            .await
            .unwrap();
        assert_eq!(
            code,
            0,
            "a daemon answered: {:?}",
            String::from_utf8_lossy(&err)
        );

        let printed = String::from_utf8(out).expect("stdout is UTF-8");
        let snapshot: serde_json::Value =
            serde_json::from_str(printed.trim()).unwrap_or_else(|e| {
                panic!(
                    "stdout must be the metrics JSON itself, not prose about it: {printed} ({e})"
                )
            });
        assert_eq!(
            snapshot["events_emitted"], 1,
            "one pulse was emitted: {printed}"
        );
        for field in [
            "events_emitted",
            "dispatcher_handled",
            "subscribers",
            "queue_depth",
            "drops_oldest",
            "subscriber_panics",
            "subscriber_timeouts",
            "recursion_blocks",
        ] {
            assert!(
                snapshot.get(field).is_some(),
                "{field} must be in what the operator reads: {printed}"
            );
        }
        assert_eq!(
            printed.trim(),
            body.trim(),
            "stdout is the daemon's body verbatim"
        );

        stub.abort();
    }

    /// The other half of the same contract: no daemon is not an idle bus, and
    /// saying so in a stderr caveat while printing zeros to stdout is the
    /// hazard -- `bus-metrics | jq` cannot see the caveat. So: exit non-zero,
    /// nothing on stdout, and the refusal names the address it looked at.
    #[tokio::test]
    async fn bus_metrics_without_a_daemon_exits_nonzero_and_prints_no_json() {
        let mut out: Vec<u8> = Vec::new();
        let mut err: Vec<u8> = Vec::new();
        let code = run_bus_metrics(false, crate::daemon_addr::DEFAULT_ADDR, &mut out, &mut err)
            .await
            .unwrap();

        assert_eq!(
            code, BUS_METRICS_FAILURE_EXIT,
            "no daemon is a failure, not an idle bus"
        );
        assert!(
            out.is_empty(),
            "a fabricated zeroed snapshot must never reach stdout: {:?}",
            String::from_utf8_lossy(&out)
        );
        let said = String::from_utf8(err).expect("stderr is UTF-8");
        assert!(
            said.contains(crate::daemon_addr::DEFAULT_ADDR)
                && said.contains("cannot read bus metrics"),
            "the refusal must name the address it could not reach: {said}"
        );
    }

    /// A daemon that answered the probe and then went away, or is wedged past
    /// the timeout, is the same absence to a script: exit 1, no JSON. The
    /// address is a dead local port, so the POST fails at once -- which is also
    /// why the request needs a timeout at all, since an unbound port on some
    /// machines hangs rather than refuses.
    #[tokio::test]
    async fn bus_metrics_exits_nonzero_when_the_daemon_never_answers() {
        let probe = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = probe.local_addr().unwrap().to_string();
        drop(probe);

        let mut out: Vec<u8> = Vec::new();
        let mut err: Vec<u8> = Vec::new();
        let code = run_bus_metrics(true, &addr, &mut out, &mut err)
            .await
            .unwrap();

        assert_eq!(code, BUS_METRICS_FAILURE_EXIT, "the daemon never answered");
        assert!(
            out.is_empty(),
            "no JSON is printed for an unreachable daemon: {:?}",
            String::from_utf8_lossy(&out)
        );
        let said = String::from_utf8(err).expect("stderr is UTF-8");
        assert!(
            said.contains(&addr) && said.contains("cannot read bus metrics"),
            "{said}"
        );
    }

    /// The POST is bounded. Untimed it could hang on a port that accepts and
    /// never replies, which is the behaviour this file documents at the
    /// readiness wait; there is no way to assert a hang from a test, so the
    /// bound itself is asserted instead.
    #[test]
    fn the_bus_metrics_post_is_bounded() {
        assert_eq!(
            BUS_METRICS_TIMEOUT,
            std::time::Duration::from_secs(10),
            "the other POSTs in this file use ten seconds; bus-metrics hangs the same way"
        );
    }

    /// A daemon that answers /health but stalls on /info must not hold
    /// `root show` forever: the GET is bounded, so identity verification
    /// falls back to Unknown and the read path can proceed.
    #[tokio::test]
    async fn the_daemon_info_get_is_bounded() {
        // A server that accepts the connection and never answers.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/info", listener.local_addr().unwrap());
        let _hold = tokio::spawn(async move {
            let mut open = Vec::new();
            while let Ok((socket, _)) = listener.accept().await {
                open.push(socket);
            }
        });
        let started = std::time::Instant::now();
        let answer = tokio::time::timeout(DAEMON_INFO_TIMEOUT * 3, fetch_daemon_info_from(&url))
            .await
            .expect("the /info GET must give up on its own");
        assert!(answer.is_none());
        assert!(started.elapsed() >= DAEMON_INFO_TIMEOUT);
    }

    /// Round 3: a daemon that cannot answer /info predates build verification,
    /// so it is older than any binary that asks -- stale by definition.
    #[test]
    fn a_daemon_without_build_info_is_stale_by_definition() {
        assert!(matches!(skew_verdict(None, (1, 2)), Skew::Stale(_)));
    }

    #[test]
    fn matching_fingerprints_are_in_sync_and_mismatches_are_stale() {
        let info = serde_json::json!({ "version": "1.7.0", "exe_hash": 7u64, "exe_len": 8u64, "started_at": 1 });
        assert!(matches!(skew_verdict(Some(&info), (7, 8)), Skew::InSync(_)));
        assert!(matches!(skew_verdict(Some(&info), (7, 9)), Skew::Stale(_)));
        assert!(matches!(skew_verdict(Some(&info), (6, 8)), Skew::Stale(_)));
    }

    /// Task 1 (J9): the gate trusts a daemon only when /info reports the
    /// build fingerprint of the binary on disk. A foreign fingerprint is
    /// refused with a message naming both, and a daemon that cannot
    /// identify itself at all is refused too -- /health answering is not
    /// identity, and a squatter answers /health.
    #[test]
    fn the_gate_verifies_daemon_identity_before_trusting_it() {
        let own = (7u64, 8u64);
        let good = serde_json::json!({ "version": "1.11.0", "exe_hash": 7u64, "exe_len": 8u64, "started_at": 1 });
        assert!(gate_verify_daemon(Some(&good), own).is_ok());

        let foreign = serde_json::json!({ "version": "9.9.9", "exe_hash": 0xdeadu64, "exe_len": 1u64, "started_at": 2 });
        let err = gate_verify_daemon(Some(&foreign), own).unwrap_err();
        assert!(
            err.contains("000000000000dead") && err.contains("0000000000000007"),
            "the refusal must name the reported and expected fingerprints: {err}"
        );

        assert!(gate_verify_daemon(None, own).is_err());
    }

    #[test]
    fn strict_gate_request_carries_the_callers_git_scope() {
        let scope = crate::task::gate::GateScope {
            branch: Some("release/v1.17.3".to_string()),
            worktree: Some("/repo/release".to_string()),
        };
        let body = task_gate_request("NeuroStrata", true, &scope);
        assert_eq!(
            body,
            serde_json::json!({
                "namespace": "NeuroStrata",
                "strict": true,
                "scope": {
                    "branch": "release/v1.17.3",
                    "worktree": "/repo/release",
                },
            })
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn task_gate_request_waits_past_the_old_ten_second_bound() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let stub = tokio::spawn(async move {
            let app = axum::Router::new().route(
                "/tasks/gate",
                axum::routing::post(|| async {
                    tokio::time::sleep(std::time::Duration::from_secs(11)).await;
                    axum::Json(serde_json::json!({ "violations": [] }))
                }),
            );
            axum::serve(listener, app).await.unwrap();
        });

        let started = std::time::Instant::now();
        let reply = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            request_task_gate(
                &reqwest::Client::new(),
                &addr,
                "test",
                true,
                &crate::task::gate::GateScope::default(),
            ),
        )
        .await
        .expect("the gate request must finish within the test's outer bound");
        assert!(
            reply.is_ok(),
            "a healthy daemon replying after eleven seconds must not time out: {:?}",
            reply
        );
        assert!(started.elapsed() >= std::time::Duration::from_secs(11));
        assert_eq!(
            task_gate_timeout(),
            std::time::Duration::from_secs(60),
            "gate timeout must stay above observed busy-gate latency with margin"
        );
        stub.abort();
    }

    /// An embedder serving GTEBaseENV15 at the fixture width: its descriptor
    /// is the shape `FastEmbedder::embedding_descriptor` produces for
    /// the GTEBaseENV15 entry, matching the descriptor the store synthesizes
    /// for the same configured entry.
    struct FallbackGTEBaseENV15Embedder;

    #[async_trait::async_trait]
    impl crate::traits::Embedder for FallbackGTEBaseENV15Embedder {
        async fn embed(&self, _text: &str) -> anyhow::Result<Vec<f32>> {
            Ok(vec![0.1, 0.2, 0.3, 0.4])
        }
        fn dimensions(&self) -> usize {
            4
        }
        fn embedder_id(&self) -> &str {
            "GTEBaseENV15"
        }
        fn embedding_descriptor(&self) -> crate::traits::EmbeddingDescriptor {
            crate::traits::EmbeddingDescriptor {
                provider: "fastembed".to_string(),
                model: "GTEBaseENV15".to_string(),
                revision: "onnx".to_string(),
                dims: 4,
                normalization: "unknown".to_string(),
                preprocessing: "unknown".to_string(),
                distance_metric: "cosine".to_string(),
            }
        }
    }

    /// Regression test for issue #75 (Codex finding T6 on PR #66): the
    /// daemon-stopped fallback `add` on a store recorded pristine
    /// under the default model, after the user configured a different
    /// model. The fallback process serves the configured model, so
    /// the pristine record must be adopted in this process and the
    /// add must proceed — re-running `add` must not loop on the
    /// guard's restart guidance forever.
    #[tokio::test]
    async fn fallback_add_on_pristine_store_adopts_configured_model_and_writes() {
        let _model_env = crate::model_choice::model_env_test_lock().await;
        let previous = std::env::var("NEUROSTRATA_MODEL").ok();
        unsafe { std::env::remove_var("NEUROSTRATA_MODEL") };
        let root =
            std::env::temp_dir().join(format!("ns-fallback-add-adopt-{}", uuid::Uuid::new_v4()));
        let config_dir = root.join("config");
        std::fs::create_dir_all(&config_dir).unwrap();
        let write_config = |model: &str| {
            std::fs::write(
                config_dir.join("embedders.json"),
                format!("[{{\"model_name\":\"{model}\",\"dimensions\":4}}]"),
            )
            .unwrap();
        };
        let db_path = root.join("ladybug.db");
        let sidecar = |db: &std::path::Path| -> serde_json::Value {
            let content =
                std::fs::read_to_string(crate::model_choice::store_state_path(db)).unwrap();
            serde_json::from_str(&content).unwrap()
        };

        // The store as the daemon left it: recorded pristine under
        // the default model (BGESmallENV15 here).
        write_config("BGESmallENV15");
        let seed = LadybugStore::for_testing(&db_path, 4)
            .expect("open temp database")
            .with_embed_config_dir(&config_dir)
            .with_serving_descriptor(Some(crate::traits::EmbeddingDescriptor {
                provider: "fastembed".to_string(),
                model: "BGESmallENV15".to_string(),
                revision: "onnx".to_string(),
                dims: 4,
                normalization: "unknown".to_string(),
                preprocessing: "unknown".to_string(),
                distance_metric: "cosine".to_string(),
            }));
        seed.init("probe").await.expect("seed init");
        assert_eq!(sidecar(&db_path)["has_data"], serde_json::json!(false));
        assert_eq!(
            sidecar(&db_path)["descriptor"]["model"],
            serde_json::json!("BGESmallENV15")
        );
        drop(seed);

        // The user configured GTEBaseENV15; the daemon is stopped, so the
        // fallback arm runs: it constructs its store unbound, builds
        // the configured embedder, and binds its descriptor.
        write_config("GTEBaseENV15");
        let vector_store: Arc<dyn VectorStore> = Arc::new(
            LadybugStore::for_testing(&db_path, 4)
                .expect("reopen temp database")
                .with_embed_config_dir(&config_dir),
        );
        let embedder: Arc<dyn crate::traits::Embedder> = Arc::new(FallbackGTEBaseENV15Embedder);
        prepare_fallback_write_store(&vector_store, &embedder, "probe")
            .await
            .expect("the fallback write preparation inits the store under the serving model");
        let vector = embedder
            .embed("a memory added while the daemon is stopped")
            .await
            .expect("embed");
        let payload = crate::traits::MemoryPayload {
            content: "a memory added while the daemon is stopped".to_string(),
            memory_type: "fact".to_string(),
            location: String::new(),
            user_id: "system".to_string(),
            agent_name: Some("NeuroStrata".to_string()),
            location_lines: String::new(),
            metadata: serde_json::json!({}),
        };
        vector_store
            .upsert("probe", "fallback-m1", vector, payload)
            .await
            .expect("the fallback add must adopt the pristine record and proceed");
        assert_eq!(
            sidecar(&db_path)["descriptor"]["model"],
            serde_json::json!("GTEBaseENV15"),
            "the pristine record is adopted to the configured model"
        );
        assert_eq!(sidecar(&db_path)["has_data"], serde_json::json!(true));
        let found = vector_store
            .search("probe", vec![0.1, 0.2, 0.3, 0.4], 5, false, false)
            .await
            .expect("search under the adopted model");
        assert!(!found.is_empty(), "the added row is searchable");
        drop(vector_store);
        let _ = std::fs::remove_dir_all(&root);
        match previous {
            Some(value) => unsafe { std::env::set_var("NEUROSTRATA_MODEL", value) },
            None => unsafe { std::env::remove_var("NEUROSTRATA_MODEL") },
        }
    }

    /// The sibling fallback Edit arm shares the Add arm's shape —
    /// bind a serving descriptor, then write through `edit_memory`'s
    /// `upsert` with no init — so it shares the defect on any store
    /// whose recorded state is still pristine when its upsert runs
    /// (here: a row-bearing store whose sidecar still reads pristine,
    /// the stale-label state the store-state tests construct by hand).
    /// Its upsert is the same guard's subject, so the arm prepares
    /// its store through the same helper and the edit proceeds after
    /// the pristine record is adopted.
    #[tokio::test]
    async fn fallback_edit_on_pristine_labelled_store_adopts_and_edits() {
        let _model_env = crate::model_choice::model_env_test_lock().await;
        let previous = std::env::var("NEUROSTRATA_MODEL").ok();
        unsafe { std::env::remove_var("NEUROSTRATA_MODEL") };
        let root =
            std::env::temp_dir().join(format!("ns-fallback-edit-adopt-{}", uuid::Uuid::new_v4()));
        let config_dir = root.join("config");
        std::fs::create_dir_all(&config_dir).unwrap();
        let write_config = |model: &str| {
            std::fs::write(
                config_dir.join("embedders.json"),
                format!("[{{\"model_name\":\"{model}\",\"dimensions\":4}}]"),
            )
            .unwrap();
        };
        let db_path = root.join("ladybug.db");
        let descriptor = |model: &str| crate::traits::EmbeddingDescriptor {
            provider: "fastembed".to_string(),
            model: model.to_string(),
            revision: "onnx".to_string(),
            dims: 4,
            normalization: "unknown".to_string(),
            preprocessing: "unknown".to_string(),
            distance_metric: "cosine".to_string(),
        };
        let payload = |content: &str| crate::traits::MemoryPayload {
            content: content.to_string(),
            memory_type: "fact".to_string(),
            location: String::new(),
            user_id: "system".to_string(),
            agent_name: Some("NeuroStrata".to_string()),
            location_lines: String::new(),
            metadata: serde_json::json!({}),
        };

        write_config("BGESmallENV15");
        let seed = LadybugStore::for_testing(&db_path, 4)
            .expect("open temp database")
            .with_embed_config_dir(&config_dir)
            .with_serving_descriptor(Some(descriptor("BGESmallENV15")));
        seed.init("probe").await.expect("seed init");
        seed.upsert("probe", "m1", vec![0.1, 0.2, 0.3, 0.4], payload("original"))
            .await
            .expect("seed upsert");
        drop(seed);
        // The stale label: the sidecar reads pristine under BGESmallENV15
        // although the table holds the seeded row.
        crate::model_choice::write_store_state_identity(
            &db_path,
            &crate::model_choice::StoreState::new(false, descriptor("BGESmallENV15")),
        )
        .expect("rewrite the sidecar to the pristine label");

        write_config("GTEBaseENV15");
        let vector_store: Arc<dyn VectorStore> = Arc::new(
            LadybugStore::for_testing(&db_path, 4)
                .expect("reopen temp database")
                .with_embed_config_dir(&config_dir),
        );
        let embedder: Arc<dyn crate::traits::Embedder> = Arc::new(FallbackGTEBaseENV15Embedder);
        prepare_fallback_write_store(&vector_store, &embedder, "probe")
            .await
            .expect("the fallback write preparation inits the store under the serving model");
        let error = crate::server::edit_memory(
            &*vector_store,
            &*embedder,
            "probe",
            "m1",
            "probe",
            "edited",
            "",
        )
        .await
        .expect_err("a stale pristine sidecar must not adopt over the persisted marker");
        assert!(
            error.to_string().contains("recorded embedding model"),
            "the refusal must name the recorded model: {error}"
        );
        let content = std::fs::read_to_string(crate::model_choice::store_state_path(&db_path))
            .expect("sidecar exists");
        let sidecar: serde_json::Value = serde_json::from_str(&content).unwrap();
        assert_eq!(
            sidecar["descriptor"]["model"],
            serde_json::json!("BGESmallENV15"),
            "a refused fallback must leave the sidecar on the marker's model"
        );
        drop(vector_store);

        // The same row is still editable under the model that actually
        // produced its vector: the refusal did not poison the store.
        write_config("BGESmallENV15");
        let matching: Arc<dyn VectorStore> = Arc::new(
            LadybugStore::for_testing(&db_path, 4)
                .expect("reopen under the recorded model")
                .with_embed_config_dir(&config_dir)
                .with_serving_descriptor(Some(descriptor("BGESmallENV15"))),
        );
        matching.init("probe").await.expect("reopen init");
        matching
            .upsert("probe", "m1", vec![0.1, 0.2, 0.3, 0.4], payload("edited"))
            .await
            .expect("the model that produced the marker must still write the store");
        let (_, edited) = matching
            .get("probe", "m1")
            .await
            .expect("get the edited row")
            .expect("the edited row exists");
        assert_eq!(edited.content, "edited");
        drop(matching);
        let _ = std::fs::remove_dir_all(&root);
        match previous {
            Some(value) => unsafe { std::env::set_var("NEUROSTRATA_MODEL", value) },
            None => unsafe { std::env::remove_var("NEUROSTRATA_MODEL") },
        }
    }

    /// Regression test for the Ingest arm of the issue #75 class
    /// (class census follow-up to Task 4): the daemon-stopped fallback
    /// `ingest` on a store recorded pristine under the default model,
    /// after the user configured a different model. Ingest writes via
    /// `ingest_directory` -> `vector_store.upsert`, the same guarded
    /// entry point as Add/Edit, so it needs the same bind+init
    /// preparation before any guarded write. This test exercises the
    /// arm's call-sequence contract at the helper seam (the arms are
    /// not invocable through `run()`): prepare via
    /// `prepare_fallback_write_store`, then a guarded upsert exactly
    /// as ingest performs it.
    #[tokio::test]
    async fn fallback_ingest_on_pristine_store_adopts_configured_model_and_writes() {
        let _model_env = crate::model_choice::model_env_test_lock().await;
        let previous = std::env::var("NEUROSTRATA_MODEL").ok();
        unsafe { std::env::remove_var("NEUROSTRATA_MODEL") };
        let root =
            std::env::temp_dir().join(format!("ns-fallback-ingest-adopt-{}", uuid::Uuid::new_v4()));
        let config_dir = root.join("config");
        std::fs::create_dir_all(&config_dir).unwrap();
        let write_config = |model: &str| {
            std::fs::write(
                config_dir.join("embedders.json"),
                format!("[{{\"model_name\":\"{model}\",\"dimensions\":4}}]"),
            )
            .unwrap();
        };
        let db_path = root.join("ladybug.db");
        let sidecar = |db: &std::path::Path| -> serde_json::Value {
            let content =
                std::fs::read_to_string(crate::model_choice::store_state_path(db)).unwrap();
            serde_json::from_str(&content).unwrap()
        };

        write_config("BGESmallENV15");
        let seed = LadybugStore::for_testing(&db_path, 4)
            .expect("open temp database")
            .with_embed_config_dir(&config_dir)
            .with_serving_descriptor(Some(crate::traits::EmbeddingDescriptor {
                provider: "fastembed".to_string(),
                model: "BGESmallENV15".to_string(),
                revision: "onnx".to_string(),
                dims: 4,
                normalization: "unknown".to_string(),
                preprocessing: "unknown".to_string(),
                distance_metric: "cosine".to_string(),
            }));
        seed.init("probe").await.expect("seed init");
        assert_eq!(sidecar(&db_path)["has_data"], serde_json::json!(false));
        assert_eq!(
            sidecar(&db_path)["descriptor"]["model"],
            serde_json::json!("BGESmallENV15")
        );
        drop(seed);

        write_config("GTEBaseENV15");
        let vector_store: Arc<dyn VectorStore> = Arc::new(
            LadybugStore::for_testing(&db_path, 4)
                .expect("reopen temp database")
                .with_embed_config_dir(&config_dir),
        );
        let embedder: Arc<dyn crate::traits::Embedder> = Arc::new(FallbackGTEBaseENV15Embedder);
        prepare_fallback_write_store(&vector_store, &embedder, "probe")
            .await
            .expect("the fallback write preparation inits the store under the serving model");
        let vector = embedder
            .embed("a node ingested while the daemon is stopped")
            .await
            .expect("embed");
        let payload = crate::traits::MemoryPayload {
            content: "a node ingested while the daemon is stopped".to_string(),
            memory_type: "fact".to_string(),
            location: String::new(),
            user_id: "system".to_string(),
            agent_name: Some("NeuroStrata".to_string()),
            location_lines: String::new(),
            metadata: serde_json::json!({}),
        };
        vector_store
            .upsert("probe", "fallback-ingest-m1", vector, payload)
            .await
            .expect("the fallback ingest must adopt the pristine record and proceed");
        assert_eq!(
            sidecar(&db_path)["descriptor"]["model"],
            serde_json::json!("GTEBaseENV15"),
            "the pristine record is adopted to the configured model"
        );
        assert_eq!(sidecar(&db_path)["has_data"], serde_json::json!(true));
        let found = vector_store
            .search("probe", vec![0.1, 0.2, 0.3, 0.4], 5, false, false)
            .await
            .expect("search under the adopted model");
        assert!(!found.is_empty(), "the ingested row is searchable");
        drop(vector_store);
        let _ = std::fs::remove_dir_all(&root);
        match previous {
            Some(value) => unsafe { std::env::set_var("NEUROSTRATA_MODEL", value) },
            None => unsafe { std::env::remove_var("NEUROSTRATA_MODEL") },
        }
    }

    /// Regression test for the issue #96 P8-1 / #85 arm class: the
    /// daemon-down fallback `SetMetadata` and `Archive` arms mutate the
    /// store through `set_metadata` / `archive_memory`, both of which
    /// write via `upsert` — the same guarded entry point Add, Edit, and
    /// Ingest already prepare for. On a store whose recorded state is
    /// stale (here: a row-bearing store whose sidecar still reads
    /// pristine under the pre-switch model), the guard refuses the
    /// write with restart guidance this path could never satisfy. The
    /// arms now build their embedder and call `prepare_fallback_write_store`
    /// before any mutation, so this test exercises the arm's
    /// call-sequence contract at the helper seam (the arms are not
    /// invocable through `run()`): prepare via the helper, then the
    /// guarded metadata write and the guarded archive exactly as the
    /// arms perform them.
    #[tokio::test]
    async fn fallback_write_arms_prepare_store_before_mutating() {
        let _model_env = crate::model_choice::model_env_test_lock().await;
        let previous = std::env::var("NEUROSTRATA_MODEL").ok();
        unsafe { std::env::remove_var("NEUROSTRATA_MODEL") };
        let root =
            std::env::temp_dir().join(format!("ns-fallback-write-arms-{}", uuid::Uuid::new_v4()));
        let config_dir = root.join("config");
        std::fs::create_dir_all(&config_dir).unwrap();
        let write_config = |model: &str| {
            std::fs::write(
                config_dir.join("embedders.json"),
                format!("[{{\"model_name\":\"{model}\",\"dimensions\":4}}]"),
            )
            .unwrap();
        };
        let db_path = root.join("ladybug.db");
        let descriptor = |model: &str| crate::traits::EmbeddingDescriptor {
            provider: "fastembed".to_string(),
            model: model.to_string(),
            revision: "onnx".to_string(),
            dims: 4,
            normalization: "unknown".to_string(),
            preprocessing: "unknown".to_string(),
            distance_metric: "cosine".to_string(),
        };
        let payload = |content: &str| crate::traits::MemoryPayload {
            content: content.to_string(),
            memory_type: "fact".to_string(),
            location: String::new(),
            user_id: "system".to_string(),
            agent_name: Some("NeuroStrata".to_string()),
            location_lines: String::new(),
            metadata: serde_json::json!({}),
        };

        write_config("BGESmallENV15");
        let seed = LadybugStore::for_testing(&db_path, 4)
            .expect("open temp database")
            .with_embed_config_dir(&config_dir)
            .with_serving_descriptor(Some(descriptor("BGESmallENV15")));
        seed.init("probe").await.expect("seed init");
        seed.upsert("probe", "m1", vec![0.1, 0.2, 0.3, 0.4], payload("original"))
            .await
            .expect("seed upsert");
        drop(seed);
        // The stale label: the sidecar reads pristine under BGESmallENV15
        // although the table holds the seeded row.
        crate::model_choice::write_store_state_identity(
            &db_path,
            &crate::model_choice::StoreState::new(false, descriptor("BGESmallENV15")),
        )
        .expect("rewrite the sidecar to the pristine label");

        write_config("GTEBaseENV15");
        let vector_store: Arc<dyn VectorStore> = Arc::new(
            LadybugStore::for_testing(&db_path, 4)
                .expect("reopen temp database")
                .with_embed_config_dir(&config_dir),
        );
        let embedder: Arc<dyn crate::traits::Embedder> = Arc::new(FallbackGTEBaseENV15Embedder);
        prepare_fallback_write_store(&vector_store, &embedder, "probe")
            .await
            .expect("the fallback write preparation inits the store under the serving model");
        let error = crate::server::set_metadata(
            &*vector_store,
            "probe",
            "m1",
            serde_json::json!({ "k": "v" }),
            "admin",
        )
        .await
        .expect_err("a stale pristine sidecar must not adopt over the persisted marker");
        assert!(
            error.to_string().contains("recorded embedding model"),
            "the refusal must name the recorded model: {error}"
        );
        let (_, row) = vector_store
            .get("probe", "m1")
            .await
            .expect("read the unchanged row")
            .expect("the row exists");
        assert!(
            row.metadata.get("k").is_none(),
            "the refused metadata write must leave the row untouched"
        );
        drop(vector_store);
        let _ = std::fs::remove_dir_all(&root);
        match previous {
            Some(value) => unsafe { std::env::set_var("NEUROSTRATA_MODEL", value) },
            None => unsafe { std::env::remove_var("NEUROSTRATA_MODEL") },
        }
    }

    fn restore_copy_fixture(
        tag: &str,
    ) -> (std::path::PathBuf, std::path::PathBuf, std::path::PathBuf) {
        let root =
            std::env::temp_dir().join(format!("ns-restore-copy-{}-{}", tag, uuid::Uuid::new_v4()));
        let snapshot_dir = root.join("snapshot");
        let target = root.join("target").join("ladybug.store");
        std::fs::create_dir_all(&snapshot_dir).unwrap();
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(snapshot_dir.join("ladybug.store"), b"snapshot-db").unwrap();
        (root, snapshot_dir, target)
    }

    fn restore_target_wal_path(target: &std::path::Path) -> std::path::PathBuf {
        let mut wal = target.as_os_str().to_os_string();
        wal.push(".wal");
        std::path::PathBuf::from(wal)
    }

    #[test]
    fn restore_copy_drops_orphan_target_wal_and_sidecar_when_snapshot_has_none() {
        let (root, snapshot_dir, target) = restore_copy_fixture("orphans");
        // The target DB file is absent (the Restore arm's guard passes),
        // but the old store's WAL and sidecar were left behind as orphans.
        let target_wal = restore_target_wal_path(&target);
        let target_sidecar = crate::model_choice::store_state_path(&target);
        std::fs::write(&target_wal, b"orphan-wal").unwrap();
        std::fs::write(&target_sidecar, b"orphan-sidecar").unwrap();

        copy_snapshot_into_place(&snapshot_dir, &target).expect("restore copy");

        assert_eq!(std::fs::read(&target).unwrap(), b"snapshot-db");
        assert!(
            !target_wal.exists(),
            "the orphan target WAL must not survive a restore whose snapshot has none"
        );
        assert!(
            !target_sidecar.exists(),
            "the orphan target sidecar must not survive a restore whose snapshot has none"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn restore_copy_overwrites_orphan_target_wal_and_sidecar_from_snapshot() {
        let (root, snapshot_dir, target) = restore_copy_fixture("overwrite");
        std::fs::write(snapshot_dir.join("ladybug.store.wal"), b"snapshot-wal").unwrap();
        std::fs::write(
            snapshot_dir.join("ladybug.store.store-state.json"),
            b"snapshot-sidecar",
        )
        .unwrap();
        let target_wal = restore_target_wal_path(&target);
        let target_sidecar = crate::model_choice::store_state_path(&target);
        std::fs::write(&target_wal, b"orphan-wal").unwrap();
        std::fs::write(&target_sidecar, b"orphan-sidecar").unwrap();

        copy_snapshot_into_place(&snapshot_dir, &target).expect("restore copy");

        assert_eq!(std::fs::read(&target).unwrap(), b"snapshot-db");
        assert_eq!(std::fs::read(&target_wal).unwrap(), b"snapshot-wal");
        assert_eq!(std::fs::read(&target_sidecar).unwrap(), b"snapshot-sidecar");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn restore_copy_without_snapshot_wal_or_sidecar_and_no_orphans_succeeds() {
        let (root, snapshot_dir, target) = restore_copy_fixture("plain");

        copy_snapshot_into_place(&snapshot_dir, &target).expect("restore copy");

        assert_eq!(std::fs::read(&target).unwrap(), b"snapshot-db");
        assert!(!restore_target_wal_path(&target).exists());
        assert!(!crate::model_choice::store_state_path(&target).exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    fn restore_verify_fixture(tag: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        // Built the way export builds a snapshot: a ladybug.store file,
        // a manifest.json carrying the snapshot format/version, and a
        // checksums.json written by write_checksums over the actual
        // bytes (which also writes the manifest.json.zst copy). No WAL
        // and no sidecar are written, so their checksums are absent —
        // verify_snapshot treats an absent, unmentioned WAL (and
        // sidecar) as not part of the snapshot.
        let root = std::env::temp_dir().join(format!(
            "ns-restore-verify-{}-{}",
            tag,
            uuid::Uuid::new_v4()
        ));
        let snapshot_dir = root.join("snapshot");
        std::fs::create_dir_all(&snapshot_dir).unwrap();
        std::fs::write(snapshot_dir.join("ladybug.store"), b"snapshot-db").unwrap();
        std::fs::write(
            snapshot_dir.join("manifest.json"),
            format!(
                "{{\"format\":\"{}\",\"version\":{},\"created_at\":\"2026-01-01T00:00:00Z\",\"coordinated\":true,\"provenance\":\"coordinated\",\"wal_kind\":\"none\"}}",
                crate::storage::snapshot::SNAPSHOT_FORMAT,
                crate::storage::snapshot::SNAPSHOT_VERSION
            ),
        )
        .unwrap();
        crate::storage::snapshot::write_checksums(&snapshot_dir).unwrap();
        (root, snapshot_dir)
    }

    #[test]
    fn restore_verify_accepts_valid_snapshot() {
        let (root, snapshot_dir) = restore_verify_fixture("valid");

        ensure_snapshot_verified(&snapshot_dir).expect("a valid snapshot verifies");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn restore_verify_rejects_tampered_store_bytes() {
        let (root, snapshot_dir) = restore_verify_fixture("tampered");
        std::fs::write(snapshot_dir.join("ladybug.store"), b"tampered-db").unwrap();

        let result = ensure_snapshot_verified(&snapshot_dir);

        assert!(
            result.is_err(),
            "store bytes that no longer match checksums.json must fail verification"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn restore_copy_rejects_bytes_changed_after_verification() {
        // Verification passes, then the snapshot member changes before the
        // copy stages it: the staged copy must be re-hashed against the
        // verified checksums and the changed bytes must not be installed.
        let (root, snapshot_dir) = restore_verify_fixture("toctou");
        ensure_snapshot_verified(&snapshot_dir).expect("a valid snapshot verifies");
        std::fs::write(snapshot_dir.join("ladybug.store"), b"changed-db!").unwrap();

        let target = root.join("target").join("ladybug.store");
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        let err = copy_snapshot_into_place(&snapshot_dir, &target)
            .expect_err("bytes changed after verification are refused");
        assert!(
            err.to_string().contains("unverified bytes")
                || err.to_string().contains("does not match"),
            "the refusal names the checksum mismatch: {err}"
        );
        assert!(
            !target.exists(),
            "the unverified bytes are not installed at the target"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn restore_verify_rejects_missing_manifest() {
        let (root, snapshot_dir) = restore_verify_fixture("no-manifest");
        std::fs::remove_file(snapshot_dir.join("manifest.json")).unwrap();

        let result = ensure_snapshot_verified(&snapshot_dir);

        assert!(
            result.is_err(),
            "a snapshot with no manifest.json must fail verification"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn restore_verify_accepts_an_uncoordinated_snapshot_whose_integrity_holds() {
        // #209: a `--no-open` snapshot is exactly what an operator restores
        // after a crash, so the restore path accepts integrity even when the
        // snapshot is not coordinated. It must not, however, claim full
        // validity: the pair was captured without the store lock.
        let (root, snapshot_dir) = restore_verify_fixture("uncoordinated");
        let manifest = std::fs::read_to_string(snapshot_dir.join("manifest.json")).unwrap();
        let manifest = manifest
            .replacen("\"coordinated\":true", "\"coordinated\":false", 1)
            .replacen(
                "\"provenance\":\"coordinated\"",
                "\"provenance\":\"unverified\"",
                1,
            );
        std::fs::write(snapshot_dir.join("manifest.json"), manifest).unwrap();
        crate::storage::snapshot::write_checksums(&snapshot_dir).unwrap();

        let report = crate::storage::verify_snapshot(&snapshot_dir).expect("integrity holds");
        assert!(report.integrity_ok);
        assert!(
            !report.valid,
            "an uncoordinated snapshot is not fully valid (#209)"
        );
        ensure_snapshot_verified(&snapshot_dir)
            .expect("an uncoordinated but intact snapshot stays restorable");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_store_lock_is_held_across_the_uncoordinated_copy_window() {
        // #241: the `--no-open` gate used to be a point-in-time probe: it took
        // the store lock, learned whether a daemon held it, and dropped the
        // handle before the first file copy. A daemon that started in between
        // was never seen, so the database, its WAL, and the checkpoint shadow
        // could be captured at different instants while every per-file check
        // still passed. The copy has to hold the lock for its whole window: a
        // competing lock must not be acquirable while it runs.
        let root = std::env::temp_dir().join(format!("ns-lock-window-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let db = root.join("ladybug.store");
        std::fs::write(&db, b"db-bytes").unwrap();
        std::fs::write(root.join("ladybug.store.wal"), b"wal-bytes").unwrap();
        std::fs::write(root.join("ladybug.store.shadow"), b"shadow-bytes").unwrap();
        let out = root.join("snapshot");

        let observed = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen = observed.clone();
        let lock_path = daemon_lock_path(&db);
        export_uncoordinated_copy_observed(&db, &out, &|member| {
            seen.lock().unwrap().push(member.to_string());
            // A daemon starting now must not be able to take the store lock.
            let contender = std::thread::spawn({
                let lock_path = lock_path.clone();
                move || {
                    let file = std::fs::OpenOptions::new()
                        .read(true)
                        .write(true)
                        .create(true)
                        .truncate(false)
                        .open(&lock_path)
                        .expect("the lock file is reachable while the copy runs");
                    file.try_lock()
                }
            });
            let outcome = contender.join().expect("the contender thread finished");
            assert!(
                matches!(outcome, Err(std::fs::TryLockError::WouldBlock)),
                "a competing lock must not be acquirable during the copy window (member {member})"
            );
        })
        .expect("the uncoordinated copy holds the store lock");

        let members = observed.lock().unwrap().clone();
        assert!(
            members.iter().any(|m| m == "ladybug.store"),
            "the store was copied: {members:?}"
        );
        assert!(
            members.iter().any(|m| m == "ladybug.store.wal"),
            "the WAL was copied: {members:?}"
        );
        assert!(
            members.iter().any(|m| m == "ladybug.store.shadow"),
            "the checkpoint shadow was copied: {members:?}"
        );
        assert!(
            out.join("ladybug.store").exists(),
            "the snapshot carries the store"
        );
        assert!(
            out.join("ladybug.store.wal").exists(),
            "the snapshot carries the WAL"
        );
        assert!(
            out.join("ladybug.store.shadow").exists(),
            "the snapshot carries the checkpoint shadow"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn no_open_backup_refuses_while_the_daemon_lock_is_held() {
        // #209: `--no-open` used to skip both coordination gates and copy the
        // mmapped database and its WAL at different instants. While a process
        // holds the store lock the store may be mid-checkpoint, so the
        // uncoordinated file copy is refused; a quiescent store still exports.
        let root = std::env::temp_dir().join(format!("ns-no-open-lock-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let db = root.join("ladybug.store");

        let lock = open_daemon_lock(&db).expect("create the daemon lock");
        lock.lock().expect("hold the daemon lock");
        assert!(
            daemon_holds_lock(&db),
            "precondition: the lock probe sees the holder"
        );

        let err = hold_store_lock_for_copy(&db)
            .expect_err("--no-open must be refused while the store lock is held");
        assert!(
            err.to_string().contains("--no-open"),
            "the refusal names the flag: {err}"
        );
        assert!(
            err.to_string().contains("without --no-open"),
            "the refusal names the coordinated route: {err}"
        );
        drop(lock);

        let quiescent = root.join("quiescent.store");
        hold_store_lock_for_copy(&quiescent)
            .expect("a quiescent store still backs up without opening");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn no_open_backup_fails_closed_when_the_lock_cannot_be_taken() {
        // #209 (V5): a lock that cannot be taken is not "the lock is free".
        // The refusal must surface the failure rather than let the copy run
        // against a store whose owner cannot be established.
        let root = std::env::temp_dir().join(format!("ns-no-open-probe-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let db = root.join("ladybug.store");
        // A directory where the lock file belongs: the lock cannot be taken.
        std::fs::create_dir_all(daemon_lock_path(&db)).unwrap();

        let err = hold_store_lock_for_copy(&db)
            .expect_err("a lock that cannot be taken must refuse --no-open");
        let message = err.to_string();
        assert!(
            message.contains("lock"),
            "the refusal names the lock it could not take: {message}"
        );
        assert!(
            message.contains("--no-open"),
            "the refusal names the flag: {message}"
        );
        assert!(
            message.contains("without --no-open"),
            "the refusal names the coordinated route: {message}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_fallback_refuses_while_the_store_lock_is_held_and_copies_nothing() {
        // #209 (J7): the automatic fallback after a refused strict open copies
        // the same files as `--no-open`, so it must take the same lock gate —
        // and it must take it before the first file copy, not after.
        let root = std::env::temp_dir().join(format!("ns-fallback-lock-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let db = root.join("ladybug.store");
        std::fs::write(&db, b"db-bytes").unwrap();
        let out = root.join("snapshot");

        let lock = open_daemon_lock(&db).expect("create the daemon lock");
        lock.lock().expect("hold the daemon lock");

        let err = export_uncoordinated_fallback(&db, &out)
            .expect_err("the fallback refuses while the store lock is held");
        assert!(
            err.to_string().contains("--no-open"),
            "the refusal names the flag: {err}"
        );
        assert!(
            !out.exists(),
            "no snapshot directory is created when the fallback refuses"
        );
        drop(lock);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_fallback_refuses_when_the_lock_cannot_be_taken() {
        // An untakeable lock means "cannot show the store is free", so the
        // automatic fallback refuses and places no snapshot (#209, J7).
        let root = std::env::temp_dir().join(format!("ns-fallback-probe-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let db = root.join("ladybug.store");
        std::fs::write(&db, b"db-bytes").unwrap();
        std::fs::create_dir_all(daemon_lock_path(&db)).unwrap();
        let out = root.join("snapshot");

        let err = export_uncoordinated_fallback(&db, &out)
            .expect_err("the fallback refuses a lock it cannot take");
        assert!(
            err.to_string().contains("lock"),
            "the refusal names the lock it could not take: {err}"
        );
        assert!(
            !out.exists(),
            "no snapshot directory is created when the fallback refuses"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_no_open_copy_refuses_while_the_lock_is_held_and_copies_nothing() {
        // The gate has to run before the first `export_database_files` call: a
        // check that fires after the copy is not a gate (#209).
        let root = std::env::temp_dir().join(format!("ns-no-open-arm-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let db = root.join("ladybug.store");
        std::fs::write(&db, b"db-bytes").unwrap();
        let out = root.join("snapshot");

        let lock = open_daemon_lock(&db).expect("create the daemon lock");
        lock.lock().expect("hold the daemon lock");

        let err = export_uncoordinated_copy(&db, &out)
            .expect_err("the no-open copy refuses while the store lock is held");
        assert!(
            err.to_string().contains("--no-open"),
            "the refusal names the flag: {err}"
        );
        assert!(
            !out.exists(),
            "no snapshot directory is created when the copy refuses"
        );
        drop(lock);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn restore_copy_places_both_wal_sides_and_drops_stale_ones() {
        // #209 (V5): a `wal_kind: both` snapshot restores both byte streams
        // under their own names. The restore set owns both companion names, so
        // whatever the target held before is replaced or dropped as a unit.
        let (root, snapshot_dir, target) = restore_copy_fixture("both-wal");
        std::fs::write(snapshot_dir.join("ladybug.store.wal"), b"active-bytes").unwrap();
        std::fs::write(
            snapshot_dir.join("ladybug.store.wal.checkpoint"),
            b"frozen-bytes",
        )
        .unwrap();
        std::fs::write(
            snapshot_dir.join("manifest.json"),
            format!(
                "{{\"format\":\"{}\",\"version\":{},\"created_at\":\"2026-01-01T00:00:00Z\",\"coordinated\":false,\"provenance\":\"unverified\",\"wal_kind\":\"both\"}}",
                crate::storage::snapshot::SNAPSHOT_FORMAT,
                crate::storage::snapshot::SNAPSHOT_VERSION
            ),
        )
        .unwrap();
        // Stale one-sided state at the target: an old active WAL, an old
        // frozen WAL, and a shadow the snapshot does not carry. All three are
        // superseded by the restore set.
        std::fs::write(restore_companion_path(&target, ".wal"), b"stale-active").unwrap();
        std::fs::write(
            restore_companion_path(&target, ".wal.checkpoint"),
            b"stale-frozen",
        )
        .unwrap();
        std::fs::write(restore_companion_path(&target, ".shadow"), b"stale-shadow").unwrap();

        copy_snapshot_into_place(&snapshot_dir, &target).expect("restore copy");

        assert_eq!(std::fs::read(&target).unwrap(), b"snapshot-db");
        assert_eq!(
            std::fs::read(restore_companion_path(&target, ".wal")).unwrap(),
            b"active-bytes",
            "the active side lands under <db>.wal"
        );
        assert_eq!(
            std::fs::read(restore_companion_path(&target, ".wal.checkpoint")).unwrap(),
            b"frozen-bytes",
            "the frozen side lands under <db>.wal.checkpoint"
        );
        assert!(
            !restore_companion_path(&target, ".shadow").exists(),
            "a stale shadow the snapshot does not carry is dropped"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn restore_copy_refuses_a_both_wal_snapshot_missing_a_side() {
        // Fail closed: a manifest that promises both sides but carries one must
        // not restore as a homogeneous pair.
        let (root, snapshot_dir, target) = restore_copy_fixture("both-missing");
        std::fs::write(snapshot_dir.join("ladybug.store.wal"), b"active-bytes").unwrap();
        std::fs::write(
            snapshot_dir.join("manifest.json"),
            format!(
                "{{\"format\":\"{}\",\"version\":{},\"created_at\":\"2026-01-01T00:00:00Z\",\"coordinated\":false,\"provenance\":\"unverified\",\"wal_kind\":\"both\"}}",
                crate::storage::snapshot::SNAPSHOT_FORMAT,
                crate::storage::snapshot::SNAPSHOT_VERSION
            ),
        )
        .unwrap();

        let err = copy_snapshot_into_place(&snapshot_dir, &target)
            .expect_err("a both-kind snapshot with one side is refused");
        assert!(
            err.to_string().contains("frozen"),
            "the refusal names the missing side: {err}"
        );
        assert!(
            !target.exists(),
            "a refused restore places no store at the target"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn restore_copy_reads_a_version_1_legacy_snapshot_as_active() {
        // Pre-#209 snapshots are version 1 with no `wal_kind`; their WAL was
        // the active `.wal`, so it keeps restoring under that name.
        let (root, snapshot_dir, target) = restore_copy_fixture("v1-legacy");
        std::fs::write(snapshot_dir.join("ladybug.store.wal"), b"legacy-wal").unwrap();
        std::fs::write(
            snapshot_dir.join("manifest.json"),
            format!(
                "{{\"format\":\"{}\",\"version\":1,\"created_at\":\"2026-01-01T00:00:00Z\"}}",
                crate::storage::snapshot::SNAPSHOT_FORMAT
            ),
        )
        .unwrap();

        copy_snapshot_into_place(&snapshot_dir, &target).expect("restore copy");

        assert_eq!(
            std::fs::read(restore_companion_path(&target, ".wal")).unwrap(),
            b"legacy-wal"
        );
        assert!(!restore_companion_path(&target, ".wal.checkpoint").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn restore_copy_refuses_a_version_1_manifest_claiming_both() {
        // #209 (J7): `both` needs format version 2. A version 1 manifest that
        // claims it is refused instead of trusted, because a v1 reader would
        // drop the frozen side.
        let (root, snapshot_dir, target) = restore_copy_fixture("v1-both");
        std::fs::write(snapshot_dir.join("ladybug.store.wal"), b"active-bytes").unwrap();
        std::fs::write(
            snapshot_dir.join("ladybug.store.wal.checkpoint"),
            b"frozen-bytes",
        )
        .unwrap();
        std::fs::write(
            snapshot_dir.join("manifest.json"),
            format!(
                "{{\"format\":\"{}\",\"version\":1,\"created_at\":\"2026-01-01T00:00:00Z\",\"wal_kind\":\"both\"}}",
                crate::storage::snapshot::SNAPSHOT_FORMAT
            ),
        )
        .unwrap();

        let err = copy_snapshot_into_place(&snapshot_dir, &target)
            .expect_err("a version 1 manifest claiming both is refused");
        assert!(
            err.to_string().contains("version 1"),
            "the refusal names the version: {err}"
        );
        assert!(
            !target.exists(),
            "a refused restore places no store at the target"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn restore_copy_refuses_a_version_2_manifest_without_wal_kind() {
        let (root, snapshot_dir, target) = restore_copy_fixture("v2-no-kind");
        std::fs::write(snapshot_dir.join("ladybug.store.wal"), b"wal-bytes").unwrap();
        std::fs::write(
            snapshot_dir.join("manifest.json"),
            format!(
                "{{\"format\":\"{}\",\"version\":2,\"created_at\":\"2026-01-01T00:00:00Z\",\"coordinated\":true}}",
                crate::storage::snapshot::SNAPSHOT_FORMAT
            ),
        )
        .unwrap();

        let err = copy_snapshot_into_place(&snapshot_dir, &target)
            .expect_err("a version 2 manifest without wal_kind is refused");
        assert!(
            err.to_string().contains("wal_kind"),
            "the refusal names the missing field: {err}"
        );
        assert!(
            !target.exists(),
            "a refused restore places no store at the target"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn restore_copy_refuses_a_none_wal_snapshot_carrying_a_wal_member() {
        // #209 (Codex P2): the manifest says there is no WAL, so a WAL member
        // is refused before any file is staged rather than silently dropped.
        let (root, snapshot_dir, target) = restore_copy_fixture("none-with-wal");
        std::fs::write(snapshot_dir.join("ladybug.store.wal"), b"unexpected-wal").unwrap();
        std::fs::write(
            snapshot_dir.join("manifest.json"),
            format!(
                "{{\"format\":\"{}\",\"version\":{},\"created_at\":\"2026-01-01T00:00:00Z\",\"coordinated\":true,\"wal_kind\":\"none\"}}",
                crate::storage::snapshot::SNAPSHOT_FORMAT,
                crate::storage::snapshot::SNAPSHOT_VERSION
            ),
        )
        .unwrap();

        let err = copy_snapshot_into_place(&snapshot_dir, &target)
            .expect_err("a none-wal snapshot carrying a WAL is refused");
        let message = err.to_string();
        assert!(
            message.contains("none") && message.contains("ladybug.store.wal"),
            "the refusal names the inconsistency: {message}"
        );
        assert!(
            !target.exists(),
            "a refused restore places no store at the target"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn restore_copy_restores_a_clean_none_wal_snapshot() {
        let (root, snapshot_dir, target) = restore_copy_fixture("none-clean");
        std::fs::write(
            snapshot_dir.join("manifest.json"),
            format!(
                "{{\"format\":\"{}\",\"version\":{},\"created_at\":\"2026-01-01T00:00:00Z\",\"coordinated\":true,\"wal_kind\":\"none\"}}",
                crate::storage::snapshot::SNAPSHOT_FORMAT,
                crate::storage::snapshot::SNAPSHOT_VERSION
            ),
        )
        .unwrap();

        copy_snapshot_into_place(&snapshot_dir, &target).expect("restore copy");

        assert_eq!(std::fs::read(&target).unwrap(), b"snapshot-db");
        assert!(
            !restore_companion_path(&target, ".wal").exists(),
            "a none-wal snapshot places no active WAL"
        );
        assert!(
            !restore_companion_path(&target, ".wal.checkpoint").exists(),
            "a none-wal snapshot places no frozen WAL"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn restore_copy_refuses_a_one_sided_snapshot_carrying_the_frozen_member() {
        // #209 (J7): `active` plus a leftover frozen member is not a pair this
        // reader owns; restoring it would place bytes the manifest never
        // promised.
        let (root, snapshot_dir, target) = restore_copy_fixture("active-with-frozen");
        std::fs::write(snapshot_dir.join("ladybug.store.wal"), b"active-bytes").unwrap();
        std::fs::write(
            snapshot_dir.join("ladybug.store.wal.checkpoint"),
            b"leftover-frozen",
        )
        .unwrap();
        std::fs::write(
            snapshot_dir.join("manifest.json"),
            format!(
                "{{\"format\":\"{}\",\"version\":{},\"created_at\":\"2026-01-01T00:00:00Z\",\"coordinated\":true,\"wal_kind\":\"active\"}}",
                crate::storage::snapshot::SNAPSHOT_FORMAT,
                crate::storage::snapshot::SNAPSHOT_VERSION
            ),
        )
        .unwrap();

        let err = copy_snapshot_into_place(&snapshot_dir, &target)
            .expect_err("a one-sided snapshot carrying the frozen member is refused");
        assert!(
            err.to_string().contains("ladybug.store.wal.checkpoint"),
            "the refusal names the unexpected member: {err}"
        );
        assert!(
            !target.exists(),
            "a refused restore places no store at the target"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn restore_copy_refuses_a_both_wal_snapshot_missing_the_active_side() {
        let (root, snapshot_dir, target) = restore_copy_fixture("both-missing-active");
        std::fs::write(
            snapshot_dir.join("ladybug.store.wal.checkpoint"),
            b"frozen-bytes",
        )
        .unwrap();
        std::fs::write(
            snapshot_dir.join("manifest.json"),
            format!(
                "{{\"format\":\"{}\",\"version\":{},\"created_at\":\"2026-01-01T00:00:00Z\",\"coordinated\":true,\"wal_kind\":\"both\"}}",
                crate::storage::snapshot::SNAPSHOT_FORMAT,
                crate::storage::snapshot::SNAPSHOT_VERSION
            ),
        )
        .unwrap();

        let err = copy_snapshot_into_place(&snapshot_dir, &target)
            .expect_err("a both-kind snapshot missing the active side is refused");
        assert!(
            err.to_string().contains("active"),
            "the refusal names the missing side: {err}"
        );
        assert!(
            !target.exists(),
            "a refused restore places no store at the target"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    fn restore_companion_path(target: &std::path::Path, suffix: &str) -> std::path::PathBuf {
        let mut path = target.as_os_str().to_os_string();
        path.push(suffix);
        std::path::PathBuf::from(path)
    }

    #[test]
    fn restore_copy_preserves_a_frozen_wal_and_the_checkpoint_shadow() {
        // #209: a snapshot of a crashed checkpoint restores its WAL under the
        // frozen name, together with the shadow and pinned marker the engine
        // needs to replay the checkpointed prefix.
        let (root, snapshot_dir, target) = restore_copy_fixture("frozen");
        std::fs::write(snapshot_dir.join("ladybug.store.wal"), b"frozen-wal").unwrap();
        std::fs::write(snapshot_dir.join("ladybug.store.shadow"), b"shadow-pages").unwrap();
        std::fs::write(
            snapshot_dir.join("ladybug.store.pinned.tmp"),
            b"pinned-marker",
        )
        .unwrap();
        std::fs::write(
            snapshot_dir.join("manifest.json"),
            format!(
                "{{\"format\":\"{}\",\"version\":{},\"created_at\":\"2026-01-01T00:00:00Z\",\"coordinated\":false,\"provenance\":\"unverified\",\"wal_kind\":\"frozen\"}}",
                crate::storage::snapshot::SNAPSHOT_FORMAT,
                crate::storage::snapshot::SNAPSHOT_VERSION
            ),
        )
        .unwrap();

        copy_snapshot_into_place(&snapshot_dir, &target).expect("restore copy");

        assert_eq!(std::fs::read(&target).unwrap(), b"snapshot-db");
        assert_eq!(
            std::fs::read(restore_companion_path(&target, ".wal.checkpoint")).unwrap(),
            b"frozen-wal",
            "a frozen checkpoint WAL is restored under its frozen name (#209)"
        );
        assert!(
            !restore_companion_path(&target, ".wal").exists(),
            "a frozen WAL must never be restored as the active WAL"
        );
        assert_eq!(
            std::fs::read(restore_companion_path(&target, ".shadow")).unwrap(),
            b"shadow-pages",
            "the checkpoint shadow is restored beside the store"
        );
        assert_eq!(
            std::fs::read(restore_companion_path(&target, ".pinned.tmp")).unwrap(),
            b"pinned-marker",
            "the pinned-checkpoint marker is restored beside the store"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn restore_copy_keeps_an_active_wal_active() {
        // Legacy snapshots carry no `wal_kind`; their WAL was copied from the
        // active `<db>.wal`, so it restores under that name as before.
        let (root, snapshot_dir, target) = restore_copy_fixture("active");
        std::fs::write(snapshot_dir.join("ladybug.store.wal"), b"active-wal").unwrap();

        copy_snapshot_into_place(&snapshot_dir, &target).expect("restore copy");

        assert_eq!(
            std::fs::read(restore_companion_path(&target, ".wal")).unwrap(),
            b"active-wal"
        );
        assert!(!restore_companion_path(&target, ".wal.checkpoint").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn restore_copy_drops_a_stale_active_wal_when_the_snapshot_wal_is_frozen() {
        // A leftover active `.wal` beside the target would pair with the
        // restored frozen `.wal.checkpoint` and make the engine refuse the
        // store, so the restore set owns both names (#209).
        let (root, snapshot_dir, target) = restore_copy_fixture("stale-active");
        std::fs::write(snapshot_dir.join("ladybug.store.wal"), b"frozen-wal").unwrap();
        std::fs::write(
            snapshot_dir.join("manifest.json"),
            format!(
                "{{\"format\":\"{}\",\"version\":{},\"created_at\":\"2026-01-01T00:00:00Z\",\"coordinated\":false,\"provenance\":\"unverified\",\"wal_kind\":\"frozen\"}}",
                crate::storage::snapshot::SNAPSHOT_FORMAT,
                crate::storage::snapshot::SNAPSHOT_VERSION
            ),
        )
        .unwrap();
        std::fs::write(
            restore_companion_path(&target, ".wal"),
            b"orphan-active-wal",
        )
        .unwrap();

        copy_snapshot_into_place(&snapshot_dir, &target).expect("restore copy");

        assert!(
            !restore_companion_path(&target, ".wal").exists(),
            "a stale active WAL must not survive a frozen-WAL restore"
        );
        assert_eq!(
            std::fs::read(restore_companion_path(&target, ".wal.checkpoint")).unwrap(),
            b"frozen-wal"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    // ── hooks install: the marker branch (root-marker spec 6.4) ──────────

    /// A fresh git checkout whose hooks go to its own `.git/hooks`, whatever
    /// the developer's global `core.hooksPath` says.
    fn hooks_repo(tmp: &tempfile::TempDir, name: &str) -> std::path::PathBuf {
        let root = dunce::canonicalize(tmp.path()).unwrap().join(name);
        std::fs::create_dir_all(&root).unwrap();
        for args in [
            &["init", "-q"][..],
            &["config", "core.hooksPath", ".git/hooks"][..],
        ] {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(&root)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        root
    }

    fn mock_registry() -> Box<dyn crate::root_marker::RootRegistry> {
        Box::new(crate::root_marker::StoreRegistry {
            store: Arc::new(crate::guard::testkit::MockStore::new()),
            emb: Some(Arc::new(crate::guard::testkit::StubEmbedder)),
            checkpoint: false,
        })
    }

    fn marker_file(root: &std::path::Path) -> std::path::PathBuf {
        root.join(".NeuroStrata").join("config.json")
    }

    #[tokio::test]
    async fn hooks_install_ask_namespace_still_installs_hooks() {
        let _env = crate::daemon::project_root_env_test_lock();
        unsafe { std::env::remove_var("NEUROSTRATA_NAMESPACE") };
        let tmp = tempfile::tempdir().unwrap();
        let root = hooks_repo(&tmp, "example-project");
        let opened = std::sync::atomic::AtomicBool::new(false);
        let opened_ref = &opened;
        let report = run_hooks_install(&root, &root, false, None, move || async move {
            opened_ref.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(mock_registry())
        })
        .await;
        assert_eq!(report.code, 0, "{report:?}");
        assert!(
            root.join(".git").join("hooks").join("pre-push").is_file(),
            "{report:?}"
        );
        assert!(
            report
                .out
                .iter()
                .any(|l| l.contains("hooks install --namespace <ns>")
                    && l.contains("example-project")),
            "{report:?}"
        );
        assert!(!marker_file(&root).exists());
        assert!(
            !opened.load(std::sync::atomic::Ordering::SeqCst),
            "no registry needed to ask"
        );
    }

    #[tokio::test]
    async fn hooks_install_after_hook_hygiene_on_a_fresh_clone_still_asks() {
        let _env = crate::daemon::project_root_env_test_lock();
        unsafe { std::env::remove_var("NEUROSTRATA_NAMESPACE") };
        let tmp = tempfile::tempdir().unwrap();
        let root = hooks_repo(&tmp, "example-project");
        std::fs::create_dir_all(root.join(".claude")).unwrap();
        // The daemon's hook refresh on a clone with only a folder name to go on.
        crate::task::hook_hygiene(&root);
        assert_eq!(
            crate::task::harness_plugins::resolve_namespace(&root)
                .expect("resolves")
                .configs,
            Vec::<(String, String)>::new(),
            "no harness config may carry the folder name"
        );
        let report =
            run_hooks_install(&root, &root, false, None, || async { Ok(mock_registry()) }).await;
        assert_eq!(report.code, 0, "{report:?}");
        assert!(
            report
                .out
                .iter()
                .any(|l| l.contains("hooks install --namespace <ns>")
                    && l.contains("example-project")),
            "{report:?}"
        );
        assert!(!marker_file(&root).exists(), "{report:?}");
    }

    #[tokio::test]
    async fn hooks_install_under_other_namespace_marker_installs_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let root = hooks_repo(&tmp, "example-project");
        std::fs::create_dir_all(root.join(".NeuroStrata")).unwrap();
        std::fs::write(
            marker_file(&root),
            br#"{"version":1,"namespace":"other-project"}"#,
        )
        .unwrap();
        let report = run_hooks_install(&root, &root, false, Some("example-project"), || async {
            Ok(mock_registry())
        })
        .await;
        assert_eq!(report.code, 1, "{report:?}");
        assert!(
            report.err.iter().any(|l| l.contains("other-project")),
            "{report:?}"
        );
        assert!(report.out.is_empty(), "{report:?}");
        assert!(!root.join(".git").join("hooks").join("pre-push").exists());
        assert!(!root.join(".git").join("hooks").join("pre-commit").exists());
        assert!(!root.join(".NeuroStrata").join("plugins").exists());
        assert_eq!(
            std::fs::read(marker_file(&root)).unwrap(),
            br#"{"version":1,"namespace":"other-project"}"#.to_vec()
        );
    }

    #[tokio::test]
    async fn hooks_install_with_daemon_unreachable_installs_hooks_without_marker() {
        let tmp = tempfile::tempdir().unwrap();
        let root = hooks_repo(&tmp, "example-project");
        let report = run_hooks_install(&root, &root, false, Some("example-project"), || async {
            Err("no daemon answered and the store is locked".to_string())
        })
        .await;
        assert_eq!(report.code, 0, "{report:?}");
        assert!(root.join(".git").join("hooks").join("pre-push").is_file());
        assert!(
            report.out.iter().any(|l| l
                == "No .NeuroStrata/config.json written: no daemon answered and the store is locked."),
            "{report:?}"
        );
        assert!(!marker_file(&root).exists());
    }

    fn harness_config_namespaces(root: &std::path::Path) -> Vec<(String, String)> {
        crate::task::harness_plugins::resolve_namespace(root)
            .map(|r| r.configs)
            .unwrap_or_default()
    }

    /// A bare `hooks install` that has to ask writes no namespace into a
    /// harness config, so a second run still asks instead of writing a
    /// marker for the folder name.
    #[tokio::test]
    async fn hooks_install_twice_without_a_namespace_still_asks() {
        let _env = crate::daemon::project_root_env_test_lock();
        unsafe { std::env::remove_var("NEUROSTRATA_NAMESPACE") };
        let tmp = tempfile::tempdir().unwrap();
        let root = hooks_repo(&tmp, "example-project");
        std::fs::create_dir_all(root.join(".claude")).unwrap();
        for run in 1..=2 {
            let report =
                run_hooks_install(&root, &root, false, None, || async { Ok(mock_registry()) })
                    .await;
            assert_eq!(report.code, 0, "run {run}: {report:?}");
            assert!(
                report
                    .out
                    .iter()
                    .any(|l| l.contains("hooks install --namespace <ns>")),
                "run {run}: {report:?}"
            );
            assert!(!marker_file(&root).exists(), "run {run}: {report:?}");
            assert_eq!(
                harness_config_namespaces(&root),
                Vec::<(String, String)>::new(),
                "run {run}"
            );
        }
        assert!(
            root.join(".NeuroStrata")
                .join("plugins")
                .join("claude")
                .exists()
        );
    }

    /// `--namespace` is the plugins' namespace too, even when the marker
    /// step could not run.
    #[tokio::test]
    async fn hooks_install_namespace_flag_reaches_the_harness_configs() {
        let _env = crate::daemon::project_root_env_test_lock();
        unsafe { std::env::remove_var("NEUROSTRATA_NAMESPACE") };
        let tmp = tempfile::tempdir().unwrap();
        let root = hooks_repo(&tmp, "example-project");
        std::fs::create_dir_all(root.join(".claude")).unwrap();
        let report = run_hooks_install(&root, &root, false, Some("team-project"), || async {
            Err("no daemon answered and the store is locked".to_string())
        })
        .await;
        assert_eq!(report.code, 0, "{report:?}");
        assert!(!marker_file(&root).exists());
        let configs = harness_config_namespaces(&root);
        assert!(!configs.is_empty(), "{report:?}");
        assert!(
            configs.iter().all(|(_, ns)| ns == "team-project"),
            "{configs:?}"
        );
    }

    /// The marker is written but the cached root cannot be set: the hooks
    /// are installed and the command fails, saying why.
    #[tokio::test]
    async fn hooks_install_fails_when_the_cached_root_is_not_set() {
        let tmp = tempfile::tempdir().unwrap();
        let root = hooks_repo(&tmp, "example-project");
        let report = run_hooks_install(&root, &root, false, Some("example-project"), || async {
            Ok(Box::new(crate::root_marker::StoreRegistry {
                store: Arc::new(crate::guard::testkit::MockStore::new()),
                emb: None,
                checkpoint: false,
            }) as Box<dyn crate::root_marker::RootRegistry>)
        })
        .await;
        assert_eq!(report.code, 1, "{report:?}");
        assert!(root.join(".git").join("hooks").join("pre-push").is_file());
        assert!(marker_file(&root).is_file());
        assert!(
            report.err.iter().any(|l| l.contains("could not be set")),
            "{report:?}"
        );
    }

    /// Run inside a split subfolder of another namespace, `hooks install`
    /// installs nothing and sends the caller to the checkout top; it never
    /// suggests replacing a marker.
    #[tokio::test]
    async fn hooks_install_inside_another_namespace_split_refuses() {
        let _env = crate::daemon::project_root_env_test_lock();
        unsafe { std::env::remove_var("NEUROSTRATA_NAMESPACE") };
        let tmp = tempfile::tempdir().unwrap();
        let root = hooks_repo(&tmp, "example-project");
        let api = root.join("api");
        for (dir, ns) in [(&root, "outer-project"), (&api, "inner-project")] {
            std::fs::create_dir_all(dir.join(".NeuroStrata")).unwrap();
            std::fs::write(
                marker_file(dir),
                format!(r#"{{"version":1,"namespace":"{ns}"}}"#),
            )
            .unwrap();
        }
        for namespace in [Some("outer-project"), None, Some("inner-project")] {
            let report = run_hooks_install(&root, &api, false, namespace, || async {
                Ok(mock_registry())
            })
            .await;
            assert_eq!(report.code, 1, "{namespace:?}: {report:?}");
            let text = report.err.join("\n");
            assert!(
                text.contains("inner-project") && text.contains("split"),
                "{text}"
            );
            assert!(!text.contains("--replace"), "{text}");
            assert!(!root.join(".git").join("hooks").join("pre-push").exists());
        }
        // From the checkout top it installs.
        let report =
            run_hooks_install(&root, &root, false, None, || async { Ok(mock_registry()) }).await;
        assert_eq!(report.code, 0, "{report:?}");
    }

    #[tokio::test]
    async fn hooks_install_with_namespace_writes_marker_and_hooks() {
        let tmp = tempfile::tempdir().unwrap();
        let root = hooks_repo(&tmp, "example-project");
        let report = run_hooks_install(&root, &root, false, Some("example-project"), || async {
            Ok(mock_registry())
        })
        .await;
        assert_eq!(report.code, 0, "{report:?}");
        assert!(root.join(".git").join("hooks").join("pre-push").is_file());
        assert!(marker_file(&root).is_file());
        assert!(
            report.out.iter().any(|l| l.starts_with("Wrote ")),
            "{report:?}"
        );
        // The file is neither committed nor ignored: one line suggests either.
        assert!(
            report.out.iter().any(|l| l.contains(".gitignore")),
            "{report:?}"
        );
    }

    /// The writer the logging tests hand the fmt layer in the stderr slot.
    /// Production passes `std::io::stderr`; a capture buffer lets a test
    /// read exactly what an operator would see without touching the
    /// process's real stderr.
    #[derive(Clone, Default)]
    struct CapturedLog(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl CapturedLog {
        fn text(&self) -> String {
            String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
        }
    }

    impl std::io::Write for CapturedLog {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    static GLOBAL_TRACING_CAPTURE: std::sync::OnceLock<CapturedLog> = std::sync::OnceLock::new();
    static GLOBAL_TRACING_INIT: std::sync::Once = std::sync::Once::new();

    /// The capture buffer behind the process-global subscriber installed
    /// through the production path ([`init_tracing_with_writer`], the
    /// function [`init_tracing`] delegates to with `std::io::stderr`).
    /// The global default can only be installed once per process, so
    /// every test that exercises it shares this one installation and
    /// distinguishes its own events by a unique marker. Callers hold the
    /// `RUST_LOG` lock (via `RustLogRestore`) so the filter installed is
    /// the default `info` filter.
    fn globally_installed_log_capture() -> &'static CapturedLog {
        let captured = GLOBAL_TRACING_CAPTURE.get_or_init(CapturedLog::default);
        GLOBAL_TRACING_INIT.call_once(|| {
            let sink = captured.clone();
            init_tracing_with_writer(move || sink.clone());
        });
        captured
    }

    /// Serializes the tests that set `RUST_LOG` (the environment is
    /// process-global) and restores the caller's prior value on drop.
    struct RustLogRestore {
        prior: Option<std::ffi::OsString>,
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    impl RustLogRestore {
        fn set(value: Option<&str>) -> Self {
            let lock = crate::daemon::project_root_env_test_lock_blocking();
            let prior = std::env::var_os("RUST_LOG");
            match value {
                Some(v) => unsafe { std::env::set_var("RUST_LOG", v) },
                None => unsafe { std::env::remove_var("RUST_LOG") },
            }
            Self { prior, _lock: lock }
        }
    }

    impl Drop for RustLogRestore {
        fn drop(&mut self) {
            match &self.prior {
                Some(v) => unsafe { std::env::set_var("RUST_LOG", v) },
                None => unsafe { std::env::remove_var("RUST_LOG") },
            }
        }
    }

    #[test]
    fn tracing_output_reaches_stderr() {
        // Default filter: info (no `RUST_LOG` set).
        let _env = RustLogRestore::set(None);
        // The event below is emitted with no `with_default` wrapper: it
        // dispatches to the subscriber installed globally through the
        // production install path, whose writer slot production fills
        // with `std::io::stderr`. If `init_tracing` failed to install
        // the global subscriber, or installed it over the wrong writer
        // or filter, this capture would not see the event.
        let captured = globally_installed_log_capture();
        // The production entry point itself also runs, and running it
        // twice in one process is not an error: a re-exec'd helper or an
        // embedded caller must never panic on the one-shot global. (Once
        // a global is installed these are no-ops, so they cannot disturb
        // the capture installed above.)
        init_tracing();
        init_tracing();

        tracing::info!("tracing_output_reaches_stderr marker");
        let text = captured.text();
        assert!(
            text.contains("tracing_output_reaches_stderr marker"),
            "the info event lands in the stderr slot: {text}"
        );
        assert!(
            text.contains("INFO"),
            "the default filter admits info, formatted with its level: {text}"
        );
        assert!(
            !text.contains('\u{1b}'),
            "the stderr sink is plain text, with ANSI escapes off: {text}"
        );
    }

    #[test]
    fn stdout_carries_no_log_output() {
        let _env = RustLogRestore::set(None);
        // The globally installed subscriber (production install path;
        // its writer slot is the stderr slot production fills with
        // `std::io::stderr`) is the only log writer in play: the event
        // below is emitted bare, with no `with_default` wrapper, so it
        // goes wherever the global subscriber sends it.
        let captured = globally_installed_log_capture();
        // A plain buffer plays stdout, written the way the stdio loop
        // writes a protocol frame.
        let mut stdout_role: Vec<u8> = Vec::new();
        stdout_role.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":1}\n");
        tracing::info!("stdout_carries_no_log_output marker");
        assert_eq!(
            String::from_utf8(stdout_role).unwrap(),
            "{\"jsonrpc\":\"2.0\",\"id\":1}\n",
            "stdout carries protocol bytes only -- no log output"
        );
        assert!(
            captured
                .text()
                .contains("stdout_carries_no_log_output marker"),
            "the log line went to the stderr slot instead"
        );
    }

    #[test]
    fn rust_log_filter_is_honored() {
        let _env = RustLogRestore::set(Some("error"));
        let captured = CapturedLog::default();
        let sink = captured.clone();
        let subscriber = tracing_fmt_subscriber(move || sink.clone(), tracing_env_filter());
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!("rust_log_filter_is_honored info marker");
            tracing::error!("rust_log_filter_is_honored error marker");
        });
        let text = captured.text();
        assert!(
            text.contains("rust_log_filter_is_honored error marker"),
            "the error event passes the RUST_LOG=error filter: {text}"
        );
        assert!(
            !text.contains("rust_log_filter_is_honored info marker"),
            "the info event is suppressed by RUST_LOG=error: {text}"
        );
    }

    #[test]
    fn unparsable_rust_log_falls_back_to_info() {
        // `lolwut` is not a level, so the directive is invalid and the
        // parser errors: the fallback must yield the `info` default -- not a
        // bricked startup, and not a permissive filter that lets everything
        // through.
        let _env = RustLogRestore::set(Some("neurostrata_mcp=lolwut"));
        let captured = CapturedLog::default();
        let sink = captured.clone();
        let subscriber = tracing_fmt_subscriber(move || sink.clone(), tracing_env_filter());
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!("unparsable_rust_log_falls_back_to_info info marker");
            tracing::debug!("unparsable_rust_log_falls_back_to_info debug marker");
        });
        let text = captured.text();
        assert!(
            text.contains("unparsable_rust_log_falls_back_to_info info marker"),
            "the info event passes the fallback filter: {text}"
        );
        assert!(
            !text.contains("unparsable_rust_log_falls_back_to_info debug marker"),
            "the debug event is suppressed -- the fallback is info, not trace: {text}"
        );
    }

    #[test]
    fn final_checkpoint_report_is_the_exit_report_whole_content() {
        let root =
            std::env::temp_dir().join(format!("ns-exit-report-content-{}", uuid::Uuid::new_v4()));
        let db = root.join("ladybug.db");
        std::fs::create_dir_all(&root).unwrap();

        // Longer stale bytes, then a shorter report: a truncate-then-write
        // must leave exactly the new report, never the old tail after it.
        std::fs::write(
            daemon_exit_report_path(&db),
            b"error: an earlier, longer report",
        )
        .unwrap();
        write_final_checkpoint_report(&db, FINAL_CHECKPOINT_OK);
        assert_eq!(
            std::fs::read_to_string(daemon_exit_report_path(&db)).unwrap(),
            format!("{}\n{}", std::process::id(), FINAL_CHECKPOINT_OK),
            "the exit report is the pid line plus the report, and nothing else"
        );

        write_final_checkpoint_report(&db, "error: the checkpoint failed");
        assert_eq!(
            std::fs::read_to_string(daemon_exit_report_path(&db)).unwrap(),
            format!("{}\nerror: the checkpoint failed", std::process::id()),
            "a shorter report leaves no tail of the previous, longer one"
        );
        assert!(
            !daemon_lock_path(&db).exists(),
            "the final checkpoint report never shares the lock file"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    fn await_restore_barrier(path: &std::path::Path) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while !path.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for the restore barrier {}",
                path.display()
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[test]
    fn restore_holds_target_open_lock_until_database_and_provenance_are_installed() {
        // A snapshot with a database bytes file and a store-state sidecar is
        // enough to make the install window observable: the sidecar is the
        // recorded provenance a concurrent opener must not see missing (or
        // unverified) before the restore releases the target.
        let (root, snapshot) = restore_verify_fixture("restore-lock");
        std::fs::write(
            snapshot.join("ladybug.store.store-state.json"),
            b"{\"version\":1}",
        )
        .unwrap();
        crate::storage::snapshot::write_checksums(&snapshot).unwrap();
        let target = root.join("target").join("ladybug.store");
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();

        restore_test_barrier::arm(&target, &root);
        let snapshot_for_thread = snapshot.clone();
        let target_for_thread = target.clone();
        let restore = std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(restore_snapshot_into(
                    &snapshot_for_thread,
                    &target_for_thread,
                ))
        });

        // Phase 1: the lock is taken before the destination is re-checked,
        // so a restore already excludes every other opener while the target
        // does not exist yet.
        await_restore_barrier(&root.join("restore-locked-entered"));
        assert!(
            !target.exists(),
            "the target is not installed before the copy starts"
        );
        assert!(
            try_take_store_lock(&target)
                .expect("the lock file can be probed")
                .is_none(),
            "the restore owns the target lock before the database exists"
        );
        std::fs::write(root.join("restore-locked-release"), b"go").unwrap();

        // Phase 2: database and provenance are installed, and the restore
        // still holds the lock through the post-install verification.
        await_restore_barrier(&root.join("restore-installed-entered"));
        assert_eq!(
            std::fs::read(&target).expect("the database is installed"),
            b"snapshot-db"
        );
        assert!(
            crate::model_choice::store_state_path(&target).exists(),
            "the store-state provenance sidecar is installed with the database"
        );
        assert!(
            try_take_store_lock(&target)
                .expect("the lock file can be probed")
                .is_none(),
            "the restore still owns the lock after database and provenance are installed"
        );
        std::fs::write(root.join("restore-installed-release"), b"go").unwrap();

        // Phase 3: verification is about to run (the store open and the
        // namespace listing). The lock must still be held at this phase
        // boundary: a restore that released the lock after installation
        // but before verification would let a concurrent opener observe
        // the store mid-verification, and this probe is what catches it.
        await_restore_barrier(&root.join("restore-verifying-entered"));
        assert!(
            try_take_store_lock(&target)
                .expect("the lock file can be probed")
                .is_none(),
            "the restore still owns the lock while verification is in progress"
        );
        std::fs::write(root.join("restore-verifying-release"), b"go").unwrap();

        let outcome = restore.join().expect("the restore thread does not panic");
        assert!(
            outcome.is_err(),
            "the fixture's database bytes are not an openable store"
        );
        assert!(
            becomes_false_soon(|| try_take_store_lock(&target)
                .expect("the lock file can be probed")
                .is_none()),
            "the target lock is released once the restore finishes, even on failure"
        );

        restore_test_barrier::disarm();
        let _ = std::fs::remove_dir_all(&root);
    }
}

/// The daemon address for every CLI HTTP call: the process-wide resolver
/// decision, or the built-in default for direct unit-test helpers.
fn resolved_daemon_addr() -> crate::daemon_addr::DaemonAddr {
    crate::daemon_addr::current_or_default()
}

/// The auth headers every CLI HTTP call carries: the daemon bearer, and
/// -- for the destructive-class commands -- the operator token (DR-5).
fn daemon_auth_headers(with_operator: bool) -> reqwest::header::HeaderMap {
    let mut headers = reqwest::header::HeaderMap::new();
    if let Some(token) = daemon::read_token_file("daemon.token")
        && let Ok(val) = reqwest::header::HeaderValue::from_str(&format!("Bearer {}", token))
    {
        headers.insert(reqwest::header::AUTHORIZATION, val);
    }
    if with_operator
        && let Some(operator) = daemon::read_token_file("operator.token")
        && let Ok(val) = reqwest::header::HeaderValue::from_str(&operator)
    {
        headers.insert(
            reqwest::header::HeaderName::from_static("x-neurostrata-operator"),
            val,
        );
    }
    headers
}

/// Build an HTTP client that carries the daemon's bearer token (if available)
/// in its default headers, so CLI proxy calls authenticate against the daemon.
fn daemon_http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .default_headers(daemon_auth_headers(false))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

/// The daemon HTTP client plus the operator token, for the CLI commands
/// whose routes are destructive-class (/shutdown, /backup): the daemon
/// refuses those with the bearer alone.
fn daemon_operator_client() -> reqwest::Client {
    reqwest::Client::builder()
        .default_headers(daemon_auth_headers(true))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

/// How long `bus-metrics` waits for the daemon's answer. Same ten seconds the
/// other POSTs in this file use, and for the same reason an unbound port on
/// this machine hangs rather than refuses: untimed, this command can hang with
/// no output at all instead of reporting a daemon that is not there.
const BUS_METRICS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// A gate scan reads the shared store and can exceed ten seconds under load.
/// Keep the request bounded without treating a slow healthy daemon as absent.
fn task_gate_timeout() -> std::time::Duration {
    std::time::Duration::from_secs(60)
}

async fn request_task_gate(
    client: &reqwest::Client,
    daemon_addr: &str,
    namespace: &str,
    strict: bool,
    scope: &crate::task::gate::GateScope,
) -> Result<serde_json::Value, String> {
    match client
        .post(format!("http://{}/tasks/gate", daemon_addr))
        .json(&task_gate_request(namespace, strict, scope))
        .timeout(task_gate_timeout())
        .send()
        .await
    {
        Ok(resp) if resp.status().is_success() => match resp.text().await {
            Ok(body) => serde_json::from_str::<serde_json::Value>(&body)
                .map_err(|e| format!("the daemon's gate reply could not be read: {}", e)),
            Err(e) => Err(format!("the daemon's gate reply could not be read: {}", e)),
        },
        Ok(resp) => Err(format!(
            "the daemon answered {} on /tasks/gate",
            resp.status()
        )),
        Err(e) => Err(format!("the request to the daemon failed: {}", e)),
    }
}

/// The exit code both refusal paths use. Non-zero so `bus-metrics | jq` and any
/// `set -e` script see the failure rather than reading absence of data as
/// "the bus is idle".
const BUS_METRICS_FAILURE_EXIT: i32 = 1;

/// What `bus-metrics` prints on the success path, and nothing else.
///
/// Split out from the command arm so the stdout an operator pipes into `jq`
/// is a thing with a test: it must be the daemon's JSON body, verbatim, with
/// no banner or caveat wrapped around it. The caveat for a missing daemon
/// goes to stderr on the other path instead.
fn print_bus_metrics_to(out: &mut impl std::io::Write, body: &str) -> std::io::Result<()> {
    writeln!(out, "{}", body)
}

/// `bus-metrics` with no daemon to ask, as the probe already found out.
///
/// No daemon is not "an idle bus": the pulses live in the process that owns the
/// store, so a bus built here to answer for it would print zeros that a script
/// cannot distinguish from a real, un-pulsed bus. So this refuses rather than
/// reporting, and says which address it looked at.
fn refuse_bus_metrics_to(err: &mut impl std::io::Write, addr: &str) -> std::io::Result<()> {
    writeln!(
        err,
        "no NeuroStrata daemon is running at {} -- cannot read bus metrics",
        addr
    )
}

/// `bus-metrics` when the daemon answered the probe but not the POST: it
/// stopped listening, or it is wedged past the timeout above. Reported like
/// any other absence, with the transport's own words kept.
fn refuse_bus_metrics_unreachable_to(
    err: &mut impl std::io::Write,
    addr: &str,
    cause: &dyn std::fmt::Display,
) -> std::io::Result<()> {
    writeln!(
        err,
        "no NeuroStrata daemon answered at {} -- cannot read bus metrics: {}",
        addr, cause
    )
}

/// `neurostrata-mcp bus-metrics`, as a function that returns an exit code
/// instead of taking the process with it.
///
/// Both halves of the contract live here so both can be tested: the success
/// path prints the daemon's `BusMetrics` JSON to `out` and returns 0, and
/// neither refusal path prints anything to `out`, says why on `err`, and
/// returns non-zero. `daemon_running` is the caller's earlier probe: it is
/// what keeps this command from touching the database at all when no daemon
/// owns it.
async fn run_bus_metrics(
    daemon_running: bool,
    addr: &str,
    out: &mut impl std::io::Write,
    err: &mut impl std::io::Write,
) -> anyhow::Result<i32> {
    if !daemon_running {
        refuse_bus_metrics_to(err, addr)?;
        return Ok(BUS_METRICS_FAILURE_EXIT);
    }

    let res = match daemon_http_client()
        .post(format!("http://{addr}/bus/metrics"))
        .timeout(BUS_METRICS_TIMEOUT)
        .send()
        .await
    {
        Ok(res) => res,
        Err(e) => {
            refuse_bus_metrics_unreachable_to(err, addr, &e)?;
            return Ok(BUS_METRICS_FAILURE_EXIT);
        }
    };
    let status = res.status();
    let body = res.text().await.unwrap_or_default();
    if !status.is_success() {
        // 404 is the expected answer from a daemon older than this route, and
        // saying so beats reporting an empty body as if the bus had said
        // nothing at all.
        writeln!(
            err,
            "POST /bus/metrics answered {}: {}",
            status.as_u16(),
            body
        )?;
        if status == reqwest::StatusCode::NOT_FOUND {
            writeln!(
                err,
                "That daemon predates the route. `neurostrata-mcp status` reports a stale daemon by comparing build fingerprints."
            )?;
        }
        return Ok(BUS_METRICS_FAILURE_EXIT);
    }

    print_bus_metrics_to(out, &body)?;
    Ok(0)
}

/// The tokio runtime, built by hand rather than by `#[tokio::main]`.
///
/// The only reason to build it by hand is the crash handler. `SA_ONSTACK`
/// runs the handler on the thread's alternate signal stack, and the Rust
/// standard library gives each thread an 8192-byte one -- too small for the
/// handler's backtrace capture, which would then fault inside the handler
/// and lose the breadcrumb. `on_thread_start` is the only hook tokio offers
/// for a per-thread setup, and it covers the worker threads.
///
/// Blocking threads never expire. The engine keeps one result buffer per
/// thread that has run a query and drops it only when the database closes, so
/// a thread that ends leaves its buffer in the pool for good. Tokio's default
/// ends a blocking thread after ten idle seconds, which fills the pool over
/// hours of ordinary use.
fn runtime() -> anyhow::Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_keep_alive(std::time::Duration::MAX)
        .on_thread_start(|| {
            if let Err(e) = crash::install_alt_stack() {
                tracing::warn!("install_alt_stack failed: {e}");
            }
        })
        .build()?)
}

/// The uncoordinated copy, with an observer that is told which member was
/// just copied.
///
/// The observer runs while the copy is still in flight, so a caller can ask
/// what the store looks like *during* the copy window rather than only
/// before or after it.
///
/// The store lock is held for the whole window (#241): the guard is dropped
/// only after the export returns, so a daemon that starts mid-copy cannot
/// change the database, its WAL, or the checkpoint shadow under the
/// snapshot's feet.
fn export_uncoordinated_copy_observed(
    db_path: &std::path::Path,
    dir: &std::path::Path,
    during_copy: &dyn Fn(&str),
) -> anyhow::Result<()> {
    let _lock = hold_store_lock_for_copy(db_path)?;
    LadybugStore::export_database_files_observed(db_path, dir, during_copy)
}

/// The uncoordinated copy: the store lock is taken and held for the whole
/// window (#241).
fn export_uncoordinated_copy(
    db_path: &std::path::Path,
    dir: &std::path::Path,
) -> anyhow::Result<()> {
    export_uncoordinated_copy_observed(db_path, dir, &|_| {})
}

/// The automatic no-open fallback used when a strict open refuses the store
/// (#196). It copies exactly the same files as `--no-open`, so it takes the
/// same lock gate before the first copy (#209) and holds the store lock for
/// the whole copy window (#241).
fn export_uncoordinated_fallback(
    db_path: &std::path::Path,
    dir: &std::path::Path,
) -> anyhow::Result<()> {
    export_uncoordinated_copy(db_path, dir)
}

/// Verify a snapshot directory before a restore copies anything from it.
///
/// Export writes `manifest.json` and `checksums.json` precisely so an
/// import can check them; restoring without this call would import a
/// tampered or corrupt snapshot — including its store-state sidecar, a
/// checksummed member — as recorded identity with no integrity check.
/// Err carries the verification error, or the report's error text when
/// verification completed but judged the snapshot invalid.
fn ensure_snapshot_verified(
    dir: &std::path::Path,
) -> anyhow::Result<Option<crate::storage::snapshot::SnapshotChecksums>> {
    match crate::storage::verify_snapshot(dir) {
        Ok(report) if report.integrity_ok => {
            // #209: an uncoordinated (`--no-open`) snapshot is precisely what
            // an operator restores after a crash, so integrity is the bar for
            // restoring. It is not a full `valid` verdict, and the restore
            // says so rather than silently promoting the snapshot.
            if !report.coordinated {
                eprintln!(
                    "WARN: snapshot in {} is uncoordinated ({}): its bytes match their checksums, but it was taken without the store lock, so the database, WAL, and shadow came from separate instants.",
                    dir.display(),
                    report.provenance
                );
            }
            // Hand the verified checksum map back: the restore must check the
            // staged copies against exactly what verification accepted, not
            // re-read a file that could have changed since (J-11).
            Ok(report.checksums)
        }
        Ok(report) => Err(anyhow::anyhow!(
            "{}",
            report
                .error
                .unwrap_or_else(|| "snapshot is not valid".to_string())
        )),
        Err(e) => Err(anyhow::anyhow!("{}", e)),
    }
}

/// Stage one snapshot member beside its target under the same hardened rules
/// as WAL preservation (`#212a`): the staged file is created exclusively
/// (`create_new`), mode 0600, and is never opened through a symlink.
///
/// The staging directory is private and newly created by this restore, so any
/// pre-existing entry at the stage path is foreign: it is refused, never
/// unlinked (J-7). A symlinked stage path is refused for the same reason.
fn stage_snapshot_member(from: &std::path::Path, stage: &std::path::Path) -> std::io::Result<u64> {
    match std::fs::symlink_metadata(stage) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                format!("refusing to stage through symlink path {stage:?}"),
            ));
        }
        Ok(_) => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                format!(
                    "refusing to overwrite an unexpected entry at stage path {stage:?}; this restore did not create it"
                ),
            ));
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    crate::store::ladybug::copy_regular_file_create_new_0600(from, stage)
}

/// Name of the creator marker written inside a restore staging directory. A
/// staging directory without it is not provably a leftover of ours until it
/// is older than [`RESTORE_STAGE_MARKER_GRACE`], and is never removed before.
const RESTORE_STAGE_MARKER: &str = "creator-pid";

/// How old a marker-less staging-shaped directory must be before reclaim may
/// take it. A live restore writes the marker immediately after creating the
/// directory, so a missing marker this old means the crash happened before
/// the write -- otherwise the directory would leak forever (P3-3).
const RESTORE_STAGE_MARKER_GRACE: std::time::Duration = std::time::Duration::from_secs(3600);

/// Companion suffixes stashed/restored as a group. Index is the stash slot
/// (`stash-<index>`) used by the stage-dir scheme; order must stay stable.
const RESTORE_COMPANION_SUFFIXES: [&str; 5] = [
    ".wal",
    ".wal.checkpoint",
    ".store-state.json",
    ".shadow",
    ".pinned.tmp",
];

/// Prefix shared by every staging directory for a target: `.<name>.restore-`.
/// A sweep matches on it, so a dead restore's leftover is findable even though
/// the rest of the name (pid + random nonce) is not predictable.
fn restore_stage_prefix(target_name: &std::ffi::OsStr) -> std::ffi::OsString {
    let mut prefix = std::ffi::OsString::from(".");
    prefix.push(target_name);
    prefix.push(".restore-");
    prefix
}

/// Recover the target file name from a stage dir named
/// `.<target>.restore-<pid>-<nonce>`. Uses encoded bytes so non-UTF-8 target
/// names survive (J-6).
fn restore_stage_target_name(stage_dir: &std::path::Path) -> Option<std::ffi::OsString> {
    let name = stage_dir.file_name()?;
    let bytes = name.as_encoded_bytes();
    if !bytes.starts_with(b".") {
        return None;
    }
    let needle = b".restore-";
    let rel = bytes[1..]
        .windows(needle.len())
        .rposition(|w| w == needle)
        .map(|p| p + 1)?;
    if rel <= 1 {
        return None;
    }
    let target = &bytes[1..rel];
    if target.is_empty() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Some(std::ffi::OsStr::from_bytes(target).to_os_string())
    }
    #[cfg(not(unix))]
    {
        // Fallback: best-effort UTF-8; non-Unix does not use the reclaim path.
        Some(std::ffi::OsString::from(
            String::from_utf8_lossy(target).into_owned(),
        ))
    }
}

/// Durable commit journal inside a restore staging directory. Each member's
/// identity is recorded before its rename and the rename is recorded after,
/// so a crash mid-commit is completed -- or, once an `abort` record exists,
/// undone -- by the next restore instead of leaving a mixed store set (P2-6).
const RESTORE_COMMIT_JOURNAL: &str = "commit-journal";

/// Which restore-set entry a journal line names: the store file itself or a
/// companion by its suffix slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum JournalSlot {
    Store,
    Companion(usize),
}

impl JournalSlot {
    fn code(self) -> usize {
        match self {
            JournalSlot::Store => 0,
            JournalSlot::Companion(index) => index + 1,
        }
    }

    fn from_code(code: usize) -> Option<Self> {
        match code {
            0 => Some(JournalSlot::Store),
            n if n <= RESTORE_COMPANION_SUFFIXES.len() => Some(JournalSlot::Companion(n - 1)),
            _ => None,
        }
    }

    fn dest(self, target: &std::path::Path) -> std::path::PathBuf {
        match self {
            JournalSlot::Store => target.to_path_buf(),
            JournalSlot::Companion(index) => {
                let mut os = target.as_os_str().to_os_string();
                os.push(RESTORE_COMPANION_SUFFIXES[index]);
                std::path::PathBuf::from(os)
            }
        }
    }
}

/// The identity fields the journal records for a staged member, compared the
/// same way [`same_moved_identity`] compares live metadata.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct JournalIdentity {
    dev: u64,
    ino: u64,
    len: u64,
    mtime: i64,
    mtime_nsec: i64,
}

impl JournalIdentity {
    fn of(meta: &std::fs::Metadata) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Self {
                dev: meta.dev(),
                ino: meta.ino(),
                len: meta.len(),
                mtime: meta.mtime(),
                mtime_nsec: meta.mtime_nsec(),
            }
        }
        #[cfg(not(unix))]
        {
            let modified = meta
                .modified()
                .ok()
                .and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok());
            Self {
                dev: 0,
                ino: 0,
                len: meta.len(),
                mtime: modified.map(|d| d.as_secs() as i64).unwrap_or(0),
                mtime_nsec: modified.map(|d| i64::from(d.subsec_nanos())).unwrap_or(0),
            }
        }
    }

    fn matches(self, meta: &std::fs::Metadata) -> bool {
        let now = Self::of(meta);
        #[cfg(unix)]
        {
            now == self
        }
        #[cfg(not(unix))]
        {
            now.len == self.len && now.mtime == self.mtime && now.mtime_nsec == self.mtime_nsec
        }
    }

    fn encode(self) -> String {
        format!(
            "{} {} {} {} {}",
            self.dev, self.ino, self.len, self.mtime, self.mtime_nsec
        )
    }

    fn parse(parts: &[&str]) -> Option<Self> {
        Some(Self {
            dev: parts.first()?.parse().ok()?,
            ino: parts.get(1)?.parse().ok()?,
            len: parts.get(2)?.parse().ok()?,
            mtime: parts.get(3)?.parse().ok()?,
            mtime_nsec: parts.get(4)?.parse().ok()?,
        })
    }
}

/// One journaled member: the stage-file index, which target entry it becomes,
/// the identity it had when staged, and whether its rename was recorded.
struct JournalMember {
    index: usize,
    slot: JournalSlot,
    identity: JournalIdentity,
    installed: bool,
}

#[derive(Default)]
struct RestoreJournal {
    members: Vec<JournalMember>,
    /// How many members the commit intended to install; a journal that does
    /// not account for all of them can never be rolled forward.
    expected: Option<usize>,
}

impl RestoreJournal {
    fn member(&mut self, index: usize) -> Option<&mut JournalMember> {
        self.members.iter_mut().find(|m| m.index == index)
    }

    /// Parse what was durably written. A torn final line (crash mid-append) is
    /// simply not a record: only complete, well-formed lines count.
    fn parse(contents: &str) -> Self {
        let mut journal = Self::default();
        for line in contents.lines() {
            let parts: Vec<&str> = line.split_whitespace().collect();
            match parts.as_slice() {
                ["m", index, code, rest @ ..] => {
                    let parsed = index
                        .parse()
                        .ok()
                        .zip(code.parse().ok().and_then(JournalSlot::from_code))
                        .zip(JournalIdentity::parse(rest));
                    let Some(((index, slot), identity)) = parsed else {
                        continue;
                    };
                    if let Some(existing) = journal.member(index) {
                        existing.slot = slot;
                        existing.identity = identity;
                        existing.installed = false;
                    } else {
                        journal.members.push(JournalMember {
                            index,
                            slot,
                            identity,
                            installed: false,
                        });
                    }
                }
                ["i", index] => {
                    if let Ok(index) = index.parse()
                        && let Some(member) = journal.member(index)
                    {
                        member.installed = true;
                    }
                }
                ["set", count] => journal.expected = count.parse().ok(),
                _ => {}
            }
        }
        journal
    }
}

/// Append one record and make it durable before the commit step it describes.
fn append_restore_journal(stage_dir: &std::path::Path, line: &str) -> std::io::Result<()> {
    use std::io::Write;
    let path = stage_dir.join(RESTORE_COMMIT_JOURNAL);
    let existed = path.exists();
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)?;
    file.write_all(line.as_bytes())?;
    file.write_all(b"\n")?;
    file.sync_all()?;
    if !existed {
        #[cfg(unix)]
        std::fs::File::open(stage_dir)?.sync_all()?;
    }
    Ok(())
}

/// Which target entry a staged member becomes, for the journal. Every member
/// is the store file or one of the stashed companion suffixes.
fn restore_journal_slot(target: &std::path::Path, dest: &std::path::Path) -> Option<JournalSlot> {
    if dest == target {
        return Some(JournalSlot::Store);
    }
    (0..RESTORE_COMPANION_SUFFIXES.len())
        .find(|index| JournalSlot::Companion(*index).dest(target) == dest)
        .map(JournalSlot::Companion)
}

/// What replaying a commit journal decided.
enum ReplayOutcome {
    /// Nothing was committed: the ordinary reclaim continues.
    NoCommit,
    /// The whole journaled set is installed and was kept (roll forward).
    Completed,
    /// The partial set was undone and the stage cleaned up.
    RolledBack,
    /// The journal describes a state that cannot be completed or undone
    /// safely; the stage directory is kept for manual recovery.
    Unfinished,
}

/// Recover a crashed restore's commit from its durable journal (P2-6).
///
/// A fully journaled and installed set is kept: every member was recorded and
/// verified, so completing is just discarding the superseded stashes. Anything
/// less is undone: a restore only runs when the target did not exist, so
/// removing the installed members and putting the stashed companions back
/// returns the target to its exact pre-restore state.
fn replay_restore_commit_journal(
    stage_dir: &std::path::Path,
    scan: &StageScan,
) -> std::io::Result<ReplayOutcome> {
    let Some(target_name) = restore_stage_target_name(stage_dir) else {
        return Ok(ReplayOutcome::Unfinished);
    };
    let Some(parent) = stage_dir.parent() else {
        return Ok(ReplayOutcome::Unfinished);
    };
    let target = parent.join(target_name);
    let Ok(contents) = std::fs::read_to_string(stage_dir.join(RESTORE_COMMIT_JOURNAL)) else {
        return Ok(ReplayOutcome::Unfinished);
    };
    let journal = RestoreJournal::parse(&contents);
    if journal.members.is_empty() {
        return Ok(ReplayOutcome::NoCommit);
    }
    let fully_installed = journal.expected == Some(journal.members.len())
        && journal.members.iter().all(|member| {
            member.installed
                && std::fs::symlink_metadata(member.slot.dest(&target))
                    .map(|meta| member.identity.matches(&meta))
                    .unwrap_or(false)
        });
    if fully_installed {
        // Discard superseded stashes and any staged-member/marker residue the
        // scan already validated, then remove the stage dir itself. The
        // creator-pid marker is a scanned entry too; leaving it behind makes
        // remove_dir fail and leaks the stage (P1 review).
        for entry in scanned_entries_matching(scan, |name| name.starts_with("stash-")) {
            let _ = std::fs::remove_file(stage_dir.join(&entry.name));
        }
        for entry in scanned_entries_matching(scan, |name| name.starts_with("member-")) {
            let _ = std::fs::remove_file(stage_dir.join(&entry.name));
        }
        let _ = std::fs::remove_file(stage_dir.join(RESTORE_COMMIT_JOURNAL));
        let _ = std::fs::remove_file(stage_dir.join(RESTORE_STAGE_MARKER));
        std::fs::remove_dir(stage_dir)?;
        return Ok(ReplayOutcome::Completed);
    }
    for member in &journal.members {
        let dest = member.slot.dest(&target);
        let ours = std::fs::symlink_metadata(&dest)
            .map(|meta| member.identity.matches(&meta))
            .unwrap_or(false);
        if ours && std::fs::remove_file(&dest).is_err() {
            return Ok(ReplayOutcome::Unfinished);
        }
    }
    for entry in scanned_entries_matching(scan, |name| name.starts_with("stash-")) {
        let Some(index) = entry
            .name
            .to_string_lossy()
            .strip_prefix("stash-")
            .and_then(|rest| rest.parse::<usize>().ok())
        else {
            return Ok(ReplayOutcome::Unfinished);
        };
        let dest = JournalSlot::Companion(index).dest(&target);
        let stash = stage_dir.join(&entry.name);
        match rename_noreplace(&stash, &dest) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            // A foreign entry now owns the companion path: keep the stash.
            Err(_) => return Ok(ReplayOutcome::Unfinished),
        }
    }
    for entry in scanned_entries_matching(scan, |name| name.starts_with("member-")) {
        let _ = std::fs::remove_file(stage_dir.join(&entry.name));
    }
    let _ = std::fs::remove_file(stage_dir.join(RESTORE_COMMIT_JOURNAL));
    let _ = std::fs::remove_file(stage_dir.join(RESTORE_STAGE_MARKER));
    std::fs::remove_dir(stage_dir)?;
    Ok(ReplayOutcome::RolledBack)
}

/// The scanned entries whose names satisfy `want`. Replay deletes only entries
/// the scan already validated, never a name read fresh from the directory.
fn scanned_entries_matching(
    scan: &StageScan,
    want: impl Fn(&str) -> bool,
) -> impl Iterator<Item = &StageEntry> {
    scan.entries
        .iter()
        .filter(move |entry| want(&entry.name.to_string_lossy()))
}

/// Whether `pid` names a live process. On Linux `/proc/<pid>` is
/// authoritative; elsewhere a pid is assumed live, because reclaiming a
/// directory on a guess is worse than refusing it.
fn process_is_alive(pid: u32) -> bool {
    #[cfg(target_os = "linux")]
    {
        std::path::Path::new(&format!("/proc/{pid}")).exists()
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        true
    }
}

/// Stage directories this process currently owns. A stage that this process
/// retained after a failed restore is removed from the set, so a later sweep
/// may reclaim it; a stage still held by an in-flight restore is not.
fn live_stages() -> &'static std::sync::Mutex<std::collections::HashSet<std::path::PathBuf>> {
    static LIVE: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashSet<std::path::PathBuf>>,
    > = std::sync::OnceLock::new();
    LIVE.get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()))
}

fn register_live_stage(stage_dir: &std::path::Path) {
    live_stages()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(stage_dir.to_path_buf());
}

fn forget_live_stage(stage_dir: &std::path::Path) {
    live_stages()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(stage_dir);
}

fn live_stage_is_registered(stage_dir: &std::path::Path) -> bool {
    live_stages()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(stage_dir)
}

/// A loud, testable sentence for a stage kept for manual recovery.
fn retained_stage_warning(stage_dir: &std::path::Path) -> String {
    let has_discard = std::fs::read_dir(stage_dir)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .any(|e| e.file_name().to_string_lossy().starts_with("discard-"));
    let cause = if has_discard {
        "quarantined foreign entries and/or stashed companions"
    } else {
        "stashed companions"
    };
    format!(
        "warning: could not fully restore {}; keeping {} for manual recovery",
        cause,
        stage_dir.display()
    )
}

/// One validated entry of a dead stage, with the identity captured at scan
/// time so cleanup can prove it unlinks the same entry it validated.
struct StageEntry {
    name: std::ffi::OsString,
    file_type: std::fs::FileType,
    meta: std::fs::Metadata,
}

struct StageScan {
    entries: Vec<StageEntry>,
    stash_indices: Vec<usize>,
    /// A durable commit journal is present; the commit must be replayed
    /// before anything is unlinked (P2-6).
    commit_journal: bool,
}

/// Whether two metadata reads still name the same directory entry. The inode
/// pair is the identity here; ctime is deliberately not compared because a
/// hard-link reservation changes the stash's link count and ctime.
fn same_stage_entry(before: &std::fs::Metadata, after: &std::fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        before.dev() == after.dev() && before.ino() == after.ino() && before.len() == after.len()
    }
    #[cfg(not(unix))]
    {
        before.len() == after.len() && before.modified().ok() == after.modified().ok()
    }
}

/// Validate a staging directory left behind by a crashed restore, returning
/// its entries (with identities) or `None` when it is not provably ours: a
/// real directory (never a symlink), owned by this user, carrying our creator
/// marker naming a pid that is no longer alive -- or, when the marker is
/// missing because the crash preceded its write, older than
/// [`RESTORE_STAGE_MARKER_GRACE`] -- and holding only entries this restore's
/// scheme creates (the marker, staged `member-*` copies, `stash-*`
/// companions). Anything else -- a live pid, a malformed marker, another
/// owner, a file or symlink, an unknown entry -- is left alone and reported
/// as not reclaimable, so a planted directory cannot be destroyed while a
/// crashed restore is still cleaned up (J-3, J-4, J-5).
fn scan_dead_stage_dir(stage_dir: &std::path::Path) -> std::io::Result<Option<StageScan>> {
    let meta = std::fs::symlink_metadata(stage_dir)?;
    if !meta.file_type().is_dir() {
        return Ok(None);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: geteuid is always safe to call.
        if meta.uid() != unsafe { libc::geteuid() } {
            return Ok(None);
        }
    }
    let marker_path = stage_dir.join(RESTORE_STAGE_MARKER);
    let marker_meta = match std::fs::symlink_metadata(&marker_path) {
        Ok(m) if m.file_type().is_file() => Some(m),
        _ => None,
    };
    // A marker-less directory is taken only after the grace period: a live
    // restore writes the marker right after the directory, so one this old
    // crashed before that write, and without reclaim it would leak forever
    // (P3-3).
    if marker_meta.is_none() {
        let old_enough = meta
            .modified()
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age >= RESTORE_STAGE_MARKER_GRACE);
        if !old_enough {
            return Ok(None);
        }
    }
    let pid: Option<u32> = match marker_meta {
        Some(_) => match std::fs::read_to_string(&marker_path) {
            Ok(marker) => match marker.trim().parse::<u32>() {
                Ok(pid) => Some(pid),
                Err(_) => return Ok(None),
            },
            Err(_) => return Ok(None),
        },
        None => None,
    };
    if let Some(pid) = pid {
        if pid == std::process::id() {
            // A stage this process retained is dead; one still in flight is not.
            if live_stage_is_registered(stage_dir) {
                return Ok(None);
            }
        } else if process_is_alive(pid) {
            return Ok(None);
        }
    }

    let mut entries: Vec<StageEntry> = Vec::new();
    let mut stash_indices: Vec<usize> = Vec::new();
    let mut commit_journal = false;
    for entry in std::fs::read_dir(stage_dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let ftype = entry.file_type()?;
        let entry_meta = std::fs::symlink_metadata(entry.path())?;
        if name == std::ffi::OsStr::new(RESTORE_COMMIT_JOURNAL) {
            if !ftype.is_file() || commit_journal {
                return Ok(None);
            }
            commit_journal = true;
            entries.push(StageEntry {
                name,
                file_type: ftype,
                meta: entry_meta,
            });
            continue;
        }
        if name == std::ffi::OsStr::new(RESTORE_STAGE_MARKER) {
            if !ftype.is_file() {
                return Ok(None);
            }
            entries.push(StageEntry {
                name,
                file_type: ftype,
                meta: entry_meta,
            });
            continue;
        }
        let name_lossy = name.to_string_lossy();
        if let Some(rest) = name_lossy.strip_prefix("member-") {
            if !ftype.is_file() || rest.is_empty() || !rest.chars().all(|c| c.is_ascii_digit()) {
                return Ok(None);
            }
            entries.push(StageEntry {
                name,
                file_type: ftype,
                meta: entry_meta,
            });
            continue;
        }
        if let Some(rest) = name_lossy.strip_prefix("stash-") {
            if !(ftype.is_file() || ftype.is_symlink()) {
                return Ok(None);
            }
            let Ok(index) = rest.parse::<usize>() else {
                return Ok(None);
            };
            if index >= RESTORE_COMPANION_SUFFIXES.len() || stash_indices.contains(&index) {
                return Ok(None);
            }
            stash_indices.push(index);
            entries.push(StageEntry {
                name,
                file_type: ftype,
                meta: entry_meta,
            });
            continue;
        }
        return Ok(None);
    }
    stash_indices.sort_unstable();
    Ok(Some(StageScan {
        entries,
        stash_indices,
        commit_journal,
    }))
}

/// Reclaim a staging directory left behind by a crashed restore (see
/// [`scan_dead_stage_dir`]). Stashes are first reserved at their companion
/// paths with no-replace hard links, so a blocked destination cannot leave an
/// earlier stash moved out of the stage: on any failure the reservations are
/// undone and the stage keeps every stash. Cleanup then re-checks every entry
/// against its scan identity, unlinks only those entries, and finishes with a
/// non-recursive directory removal, so an entry planted after the scan is
/// never deleted.
fn reclaim_dead_stage_dir(stage_dir: &std::path::Path) -> std::io::Result<bool> {
    let Some(scan) = scan_dead_stage_dir(stage_dir)? else {
        return Ok(false);
    };
    #[cfg(test)]
    restore_commit_hook::hit(stage_dir, "reclaim_scanned", 0, stage_dir);
    if scan.commit_journal {
        // A journaled commit is replayed before anything is unlinked: the
        // stage may hold the only copy of a member the commit had not yet
        // installed, and deleting it would finish a crash as data loss
        // (P2-6).
        match replay_restore_commit_journal(stage_dir, &scan)? {
            ReplayOutcome::NoCommit => {}
            ReplayOutcome::Completed | ReplayOutcome::RolledBack => return Ok(true),
            ReplayOutcome::Unfinished => return Ok(false),
        }
    }
    reclaim_scanned_stage(stage_dir, &scan)
}

fn reclaim_scanned_stage(stage_dir: &std::path::Path, scan: &StageScan) -> std::io::Result<bool> {
    let mut reserved: Vec<(std::path::PathBuf, std::path::PathBuf, usize)> = Vec::new();
    if !scan.stash_indices.is_empty() {
        let Some(target_name) = restore_stage_target_name(stage_dir) else {
            return Ok(false);
        };
        let Some(parent) = stage_dir.parent() else {
            return Ok(false);
        };
        let target = parent.join(&target_name);
        for index in &scan.stash_indices {
            let mut dest_os = target.as_os_str().to_os_string();
            dest_os.push(RESTORE_COMPANION_SUFFIXES[*index]);
            let dest = std::path::PathBuf::from(dest_os);
            let stash = stage_dir.join(format!("stash-{index}"));
            let Ok(stash_meta) = std::fs::symlink_metadata(&stash) else {
                undo_reserved_stash_links(&reserved, stage_dir);
                return Ok(false);
            };
            let stash_ftype = stash_meta.file_type();
            // A hard link reserves the destination without moving the sole
            // copy: a later refusal can undo every earlier reservation.
            match std::fs::hard_link(&stash, &dest) {
                Ok(()) => reserved.push((dest, stash, *index)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    // Self-heal a crash window: a previous attempt may have
                    // reserved this dest (hard link to the same stash inode)
                    // before dying. If the existing dest is already our
                    // reservation, keep it and continue.
                    let already_ours = std::fs::symlink_metadata(&dest)
                        .ok()
                        .map(|dm| {
                            same_stage_entry(&stash_meta, &dm) && dm.file_type() == stash_ftype
                        })
                        .unwrap_or(false);
                    if already_ours {
                        reserved.push((dest, stash, *index));
                    } else {
                        undo_reserved_stash_links(&reserved, stage_dir);
                        return Ok(false);
                    }
                }
                Err(_) => {
                    undo_reserved_stash_links(&reserved, stage_dir);
                    return Ok(false);
                }
            }
        }
    }

    // Re-validate the exact entries the scan accepted before deleting anything.
    let expected: std::collections::HashSet<&std::ffi::OsStr> =
        scan.entries.iter().map(|e| e.name.as_os_str()).collect();
    let rd = match std::fs::read_dir(stage_dir) {
        Ok(rd) => rd,
        Err(e) => {
            undo_reserved_stash_links(&reserved, stage_dir);
            return Err(e);
        }
    };
    for entry in rd.flatten() {
        if !expected.contains(entry.file_name().as_os_str()) {
            undo_reserved_stash_links(&reserved, stage_dir);
            return Ok(false);
        }
    }
    for entry in &scan.entries {
        let path = stage_dir.join(&entry.name);
        let Ok(now) = std::fs::symlink_metadata(&path) else {
            undo_reserved_stash_links(&reserved, stage_dir);
            return Ok(false);
        };
        if now.file_type() != entry.file_type || !same_stage_entry(&entry.meta, &now) {
            undo_reserved_stash_links(&reserved, stage_dir);
            return Ok(false);
        }
    }

    // Unlink non-stash entries first so every stash file still exists if a
    // non-stash validation/unlink fails and reservations must be undone.
    // Stash entries are unlinked last; if a stash is already gone during undo,
    // undo_reserved_stash_links preserves the destination hard link in place
    // and never touches foreign entries.
    let mut order: Vec<usize> = (0..scan.entries.len()).collect();
    order.sort_by_key(|i| stage_cleanup_sort_key(&scan.entries[*i].name));
    for (pos, entry_idx) in order.iter().copied().enumerate() {
        let entry = &scan.entries[entry_idx];
        let path = stage_dir.join(&entry.name);
        #[cfg(test)]
        restore_commit_hook::hit(stage_dir, "reclaim_before_unlink", pos, &path);
        #[cfg(not(test))]
        let _ = pos;
        let Ok(now) = std::fs::symlink_metadata(&path) else {
            undo_reserved_stash_links(&reserved, stage_dir);
            return Ok(false);
        };
        if now.file_type() != entry.file_type || !same_stage_entry(&entry.meta, &now) {
            undo_reserved_stash_links(&reserved, stage_dir);
            return Ok(false);
        }
        // The check above and the unlink cannot be one step on the path, so
        // the entry is first renamed into a private quarantine name and the
        // identity is re-checked on the moved inode (P2-5). A foreign entry
        // swapped in between is renamed back, never deleted. The quarantine
        // placeholder is created exclusively: an existing entry under that
        // name is someone else's and is left alone.
        #[cfg(test)]
        restore_commit_hook::hit(stage_dir, "reclaim_before_quarantine", pos, &path);
        let quarantine = stage_dir.join(format!(".reclaim-{}-{pos}", std::process::id()));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&quarantine)
        {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                undo_reserved_stash_links(&reserved, stage_dir);
                return Ok(false);
            }
            Err(e) => {
                undo_reserved_stash_links(&reserved, stage_dir);
                return Err(e);
            }
        }
        if let Err(e) = std::fs::rename(&path, &quarantine) {
            let _ = std::fs::remove_file(&quarantine);
            undo_reserved_stash_links(&reserved, stage_dir);
            return Err(e);
        }
        let Ok(moved) = std::fs::symlink_metadata(&quarantine) else {
            undo_reserved_stash_links(&reserved, stage_dir);
            return Ok(false);
        };
        if moved.file_type() != entry.file_type || !same_stage_entry(&entry.meta, &moved) {
            let _ = std::fs::rename(&quarantine, &path);
            undo_reserved_stash_links(&reserved, stage_dir);
            return Ok(false);
        }
        if let Err(e) = std::fs::remove_file(&quarantine) {
            let _ = std::fs::rename(&quarantine, &path);
            undo_reserved_stash_links(&reserved, stage_dir);
            return Err(e);
        }
    }
    std::fs::remove_dir(stage_dir)?;
    forget_live_stage(stage_dir);
    Ok(true)
}

/// Sort key for reclaim cleanup: non-stash entries first, stash entries last.
fn stage_cleanup_sort_key(name: &std::ffi::OsStr) -> u8 {
    if name.to_string_lossy().starts_with("stash-") {
        1
    } else {
        0
    }
}

/// Undo stash reservations: each destination is quarantined and inspected
/// before it is unlinked, so a foreign entry swapped in is preserved.
/// When the stash file is already gone, the destination hard link may be the
/// sole remaining copy of the companion: preserve it in place (never
/// quarantine/unlink it) and never touch a foreign entry.
fn undo_reserved_stash_links(
    reserved: &[(std::path::PathBuf, std::path::PathBuf, usize)],
    stage_dir: &std::path::Path,
) {
    for (dest, stash, index) in reserved.iter().rev() {
        let stash_meta = std::fs::symlink_metadata(stash).ok();
        let (identity_meta, pinned): (&std::fs::Metadata, Option<std::fs::File>) = match &stash_meta
        {
            Some(m) => {
                // Pin the stash's own identity without following a symlink
                // stash to its target: the reservation at `dest` is a hard
                // link to the entry itself, so a followed target can never
                // match and would leave the companion occupied. Only open a
                // pin for regular files (not FIFOs/symlinks/devices).
                let pin = if m.file_type().is_file() {
                    open_pinned_nofollow(stash)
                } else {
                    None
                };
                (m, pin)
            }
            None => {
                // Stash already unlinked (e.g. partial cleanup/crash window):
                // the destination may be the only remaining copy. Preserve it
                // in place; do not quarantine or unlink.
                continue;
            }
        };
        let _ = remove_installed_member_if_ours(
            dest,
            Some(identity_meta),
            pinned.as_ref(),
            stage_dir,
            1000 + index,
        );
    }
}

/// `FILE_FLAG_OPEN_REPARSE_POINT`: open the final component itself, never the
/// target a symlink or junction points at.
#[cfg(windows)]
const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;

/// `FILE_ATTRIBUTE_REPARSE_POINT`: the opened object is a link/junction.
#[cfg(windows)]
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;

/// Open `path` for identity pinning without following a final symlink.
///
/// Unix uses `O_NOFOLLOW`; Windows uses `FILE_FLAG_OPEN_REPARSE_POINT`, so the
/// handle is the link itself and its metadata matches the `symlink_metadata`
/// identity the caller captured. A platform with neither has no portable
/// no-follow open: there only regular files are pinned, and the documented
/// protection is weaker.
fn open_pinned_nofollow(path: &std::path::Path) -> Option<std::fs::File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)
            .ok()
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
            .ok()
    }
    #[cfg(not(any(unix, windows)))]
    {
        std::fs::symlink_metadata(path)
            .ok()
            .filter(|meta| meta.file_type().is_file())
            .and_then(|_| std::fs::File::open(path).ok())
    }
}

/// Remove every reclaimable dead-restore staging directory for a target.
/// Best-effort: an entry that cannot be proven to be ours is left alone, and
/// the sweep never blocks the restore that follows (J-3).
fn sweep_dead_stage_dirs(parent: &std::path::Path, prefix: &std::ffi::OsStr) {
    let Ok(entries) = std::fs::read_dir(parent) else {
        return;
    };
    let prefix = prefix.as_encoded_bytes();
    for entry in entries.flatten() {
        if !entry.file_name().as_encoded_bytes().starts_with(prefix) {
            continue;
        }
        let _ = reclaim_dead_stage_dir(&entry.path());
    }
}

/// An unpredictable nonce for the staging directory name. An attacker who can
/// write in the parent directory must not be able to pre-plant an entry for
/// every name a restore might pick and durably block it (J-4).
/// A nonce for a restore stage name. No entropy source is an error, never a
/// clock^pid fallback: a predictable stage name is plantable (P3-2).
fn restore_stage_nonce() -> std::io::Result<u64> {
    restore_stage_nonce_with(|bytes| openssl::rand::rand_bytes(bytes).ok())
}

/// The policy, split from the RNG so the fail-closed leg is testable: a draw
/// that produced nothing is an error, a successful one is the nonce.
fn restore_stage_nonce_with(draw: impl FnOnce(&mut [u8]) -> Option<()>) -> std::io::Result<u64> {
    let mut bytes = [0u8; 8];
    draw(&mut bytes).ok_or_else(|| {
        std::io::Error::other(
            "no entropy source for a restore stage name; refusing a predictable nonce",
        )
    })?;
    Ok(u64::from_le_bytes(bytes))
}

/// Create a fresh private staging directory for `target` in its parent.
///
/// Dead leftovers are swept first, then a name with a random nonce is created
/// exclusively (`create_dir`, so a collision is an error, never a reuse). A
/// pre-existing entry -- planted or otherwise -- is never deleted or written
/// into; a collision simply moves on to the next nonce (J-3, J-4, J-5).
fn create_restore_stage_dir(
    parent: &std::path::Path,
    prefix: &std::ffi::OsStr,
    pid: u32,
) -> std::io::Result<std::path::PathBuf> {
    sweep_dead_stage_dirs(parent, prefix);
    for _ in 0..64 {
        let mut name = prefix.to_os_string();
        name.push(format!("{pid}-{:016x}", restore_stage_nonce()?));
        let candidate = parent.join(name);
        #[cfg(unix)]
        let created = {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new().mode(0o700).create(&candidate)
        };
        #[cfg(not(unix))]
        let created = std::fs::DirBuilder::new().create(&candidate);
        match created {
            Ok(()) => {
                register_live_stage(&candidate);
                return Ok(candidate);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "could not create a fresh restore staging directory after 64 attempts",
    ))
}

/// Hash a staged member through an open handle and keep that handle: the
/// identity recorded here is the inode the commit must install. A path
/// swapped between the hash and the rename is caught by comparing the
/// installed entry against this identity after the rename, so the file that
/// was verified is the file that stays installed or the restore rolls back
/// (J-1, J-9, J-10).
fn hash_staged_file(
    stage: &std::path::Path,
) -> anyhow::Result<(String, std::fs::File, std::fs::Metadata)> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    #[cfg(unix)]
    let mut file = {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(stage)?
    };
    #[cfg(not(unix))]
    let mut file = std::fs::File::open(stage)?;
    let before = file.metadata()?;
    if !before.file_type().is_file() {
        return Err(anyhow::anyhow!(
            "the staged {} is not a regular file; refusing to install it",
            stage.display()
        ));
    }
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 65536];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let after = file.metadata()?;
    if !same_staged_identity(&before, &after) {
        return Err(anyhow::anyhow!(
            "the staged {} changed while it was being hashed; refusing to install bytes that may not match the verified checksum",
            stage.display()
        ));
    }
    Ok((hex::encode(hasher.finalize()), file, after))
}

/// The identity fields compared across the hash step. ctime is the inode
/// change time: userspace cannot set it, so a reused inode or a same-length
/// in-place rewrite cannot spoof the identity (J-9, J-10).
#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct StagedIdentity {
    dev: u64,
    ino: u64,
    len: u64,
    ctime: i64,
    ctime_nsec: i64,
}

#[cfg(unix)]
impl StagedIdentity {
    fn of(meta: &std::fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        Self {
            dev: meta.dev(),
            ino: meta.ino(),
            len: meta.len(),
            ctime: meta.ctime(),
            ctime_nsec: meta.ctime_nsec(),
        }
    }
}

#[cfg(unix)]
fn staged_identities_match(before: &StagedIdentity, after: &StagedIdentity) -> bool {
    before == after
}

/// Whether two metadata reads describe the same staged file. Step A1 hashes a
/// file and then installs it by rename, so the identity (device, inode,
/// length, ctime) must be unchanged across the hash or the installed bytes are not
/// the verified ones (J-9, J-10).
fn same_staged_identity(before: &std::fs::Metadata, after: &std::fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        staged_identities_match(&StagedIdentity::of(before), &StagedIdentity::of(after))
    }
    #[cfg(not(unix))]
    {
        before.len() == after.len() && before.modified().ok() == after.modified().ok()
    }
}

/// Whether two metadata reads name the same entry after a rename moved it.
/// A rename updates ctime, so ctime cannot be compared across one; mtime and
/// length survive, and dev/ino pin the inode.
fn same_moved_identity(before: &std::fs::Metadata, after: &std::fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        before.dev() == after.dev()
            && before.ino() == after.ino()
            && before.len() == after.len()
            && before.mtime() == after.mtime()
            && before.mtime_nsec() == after.mtime_nsec()
    }
    #[cfg(not(unix))]
    {
        before.len() == after.len() && before.modified().ok() == after.modified().ok()
    }
}

/// The identity fields compared for a handle-pinned member.
#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PinnedIdentity {
    dev: u64,
    ino: u64,
    len: u64,
    mode_kind: u64,
}

#[cfg(unix)]
impl PinnedIdentity {
    fn of(meta: &std::fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        Self {
            dev: meta.dev(),
            ino: meta.ino(),
            len: meta.len(),
            mode_kind: u64::from(meta.mode()) & u64::from(libc::S_IFMT),
        }
    }
}

#[cfg(unix)]
fn pinned_identities_match(pinned: &PinnedIdentity, now: &PinnedIdentity) -> bool {
    pinned == now
}

/// Whether path metadata still names the inode pinned by an open handle.
/// While the handle is open its inode cannot be reused, so dev/ino is decisive
/// even after a rename changed ctime. The file type must also match so a
/// type-swap fails closed.
fn same_pinned_identity(pinned: &std::fs::Metadata, now: &std::fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        pinned_identities_match(&PinnedIdentity::of(pinned), &PinnedIdentity::of(now))
    }
    #[cfg(not(unix))]
    {
        same_moved_identity(pinned, now)
    }
}

/// Remove a committed member during rollback only when the dest still has the
/// same inode identity as the staged file this restore installed.
///
/// The entry at `dest` is first moved into this restore's private stage
/// directory and only then inspected. A foreign or replaced file is never
/// unlinked: it is put back with a no-replace rename (and, if that slot was
/// re-occupied, kept in the stage for manual recovery). Returns true when the
/// destination no longer holds an installed member of ours.
fn remove_installed_member_if_ours(
    dest: &std::path::Path,
    identity: Option<&std::fs::Metadata>,
    pinned: Option<&std::fs::File>,
    stage_dir: &std::path::Path,
    slot: usize,
) -> bool {
    let Some(identity) = identity else {
        return true;
    };
    let quarantine = stage_dir.join(format!("discard-{slot}"));
    // Never replace an earlier quarantined entry: a plain rename would.
    if let Err(e) = rename_noreplace(dest, &quarantine) {
        // An absent destination holds nothing of ours: already removed.
        return e.kind() == std::io::ErrorKind::NotFound;
    }
    let ours = std::fs::symlink_metadata(&quarantine)
        .map(|now| match pinned {
            Some(pinned) => pinned
                .metadata()
                .map(|pinned| same_pinned_identity(&pinned, &now))
                .unwrap_or(false),
            None => same_moved_identity(identity, &now),
        })
        .unwrap_or(false);
    if ours {
        let _ = std::fs::remove_file(&quarantine);
        true
    } else {
        let _ = rename_noreplace(&quarantine, dest);
        false
    }
}

/// Whether the stage directory can be dropped without deleting an entry the
/// restore did not create. `discard-*` holds a foreign entry that could not be
/// put back; it must survive for manual recovery.
fn stage_is_safe_to_drop(stage_dir: &std::path::Path) -> bool {
    let Ok(entries) = std::fs::read_dir(stage_dir) else {
        return true;
    };
    for entry in entries.flatten() {
        if entry.file_name().to_string_lossy().starts_with("discard-") {
            return false;
        }
    }
    true
}

/// Rename `src` to `dest` without replacing an existing `dest`.
///
/// Linux: atomic `renameat2(RENAME_NOREPLACE)` closes the check-then-rename
/// TOCTOU where a same-account writer could occupy `dest` between the
/// existence check and a plain `rename` (#746).
///
/// Non-Linux Unix: `linkat` (flags=0, no symlink follow) + `unlink` keeps the
/// no-clobber invariant atomic; the move itself is two steps, but a crash
/// between them leaves both copies (dest occupied, src still present) which is
/// safe for stash recovery. Windows: `std::fs::rename` already errors when the
/// destination exists.
fn rename_noreplace(src: &std::path::Path, dest: &std::path::Path) -> std::io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::ffi::OsStrExt;
        let src_c = std::ffi::CString::new(src.as_os_str().as_bytes()).map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "src path contains NUL")
        })?;
        let dest_c = std::ffi::CString::new(dest.as_os_str().as_bytes()).map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "dest path contains NUL")
        })?;
        // SAFETY: paths are valid C strings; renameat2 is a Linux syscall.
        let rc = unsafe {
            libc::renameat2(
                libc::AT_FDCWD,
                src_c.as_ptr(),
                libc::AT_FDCWD,
                dest_c.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        };
        if rc == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        use std::os::unix::ffi::OsStrExt;
        let src_c = std::ffi::CString::new(src.as_os_str().as_bytes()).map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "src path contains NUL")
        })?;
        let dest_c = std::ffi::CString::new(dest.as_os_str().as_bytes()).map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "dest path contains NUL")
        })?;
        // SAFETY: valid C strings; linkat with flags=0 does not follow symlinks.
        let rc = unsafe {
            libc::linkat(
                libc::AT_FDCWD,
                src_c.as_ptr(),
                libc::AT_FDCWD,
                dest_c.as_ptr(),
                0,
            )
        };
        if rc != 0 {
            return Err(std::io::Error::last_os_error());
        }
        if let Err(e) = std::fs::remove_file(src) {
            let _ = std::fs::remove_file(dest);
            return Err(e);
        }
        Ok(())
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn MoveFileExW(
                lp_existing_file_name: *const u16,
                lp_new_file_name: *const u16,
                dw_flags: u32,
            ) -> i32;
        }
        fn to_wide(s: &std::path::Path) -> Vec<u16> {
            s.as_os_str()
                .encode_wide()
                .chain(std::iter::once(0))
                .collect()
        }
        let src_w = to_wide(src);
        let dest_w = to_wide(dest);
        // Flags 0: do not replace an existing destination (MOVEFILE_REPLACE_EXISTING not set).
        let ok = unsafe { MoveFileExW(src_w.as_ptr(), dest_w.as_ptr(), 0) };
        if ok == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(not(any(unix, windows)))]
    {
        // No atomic no-replace rename primitive is available here; refuse to
        // clobber an existing destination.
        if std::fs::symlink_metadata(dest).is_ok() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "destination exists",
            ));
        }
        std::fs::rename(src, dest)
    }
}

/// Restore a stashed companion during rollback only into an empty slot. A
/// foreign file swapped into the destination after install is never
/// overwritten: the stash stays in the stage dir for manual recovery, and
/// the caller keeps that dir instead of deleting it (#746).
fn restore_stashed_companion_if_empty(prev: &std::path::Path, dest: &std::path::Path) -> bool {
    // Atomic no-replace: a dangling symlink or any occupant makes rename_noreplace
    // fail with AlreadyExists, so there is no check-then-rename TOCTOU window.
    match rename_noreplace(prev, dest) {
        Ok(()) => true,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => false,
        Err(_) => false,
    }
}

/// Put every stashed companion back into an empty slot, then drop the stage
/// dir only when none was left behind. A stash that cannot be restored stays
/// in the stage dir with its creator marker for the next reclaim (#746).
fn restore_stashed_companions(
    stashed: &[(std::path::PathBuf, std::path::PathBuf)],
    stage_dir: &std::path::Path,
) -> bool {
    let mut all_restored = true;
    for (prev, dest) in stashed {
        if !restore_stashed_companion_if_empty(prev, dest) {
            all_restored = false;
        }
    }
    if all_restored && stage_is_safe_to_drop(stage_dir) {
        let _ = std::fs::remove_dir_all(stage_dir);
    }
    // Whether dropped or retained, this stage is no longer in flight: a later
    // sweep in this process may reclaim it.
    forget_live_stage(stage_dir);
    all_restored && !stage_dir.exists()
}

/// Copy a snapshot's files into place for a restore: the store file, its
/// WAL under the role the snapshot recorded, the checkpoint shadow and its
/// pinned marker, and the store-state sidecar. Extracted from the Restore arm
/// so the copy logic is testable without driving the whole CLI.
///
/// The copies are staged inside a private, randomly named sibling directory
/// (`.<target-name>.restore-<pid>-<nonce>`) and renamed into place only after
/// the whole set copied and verified: a companion copy that fails must not
/// leave the store file (or a half-written companion) at the target, and a
/// failed restore must not trample a pre-existing store's companions
/// (issue #87).
///
/// Companion names belong to the restore set as a group (#209): a snapshot
/// whose WAL was frozen restores `<db>.wal.checkpoint`, so a stale
/// `<db>.wal` at the target is removed with the set rather than left to pair
/// with it; a mixed pair (`wal_kind: both`) restores both streams. Snapshots
/// written before #209 carry no `wal_kind`; their WAL was copied from the
/// active `<db>.wal`, so they restore under that name.
#[cfg(test)]
fn copy_snapshot_into_place(
    snapshot_dir: &std::path::Path,
    target: &std::path::Path,
) -> anyhow::Result<()> {
    // Test-only convenience over `copy_snapshot_into_place_verified`: it is
    // the same production copy path, with the checksum map read from the
    // snapshot instead of handed in by a verification report. The production
    // Restore arm (`restore_snapshot_into`) calls the verified function
    // directly with the map it already accepted (J-11); this wrapper exists so
    // a test can drive that path without one.
    let checksums_path = snapshot_dir.join("checksums.json");
    let checksums = if checksums_path.exists() {
        let raw = std::fs::read_to_string(&checksums_path)?;
        Some(serde_json::from_str::<
            crate::storage::snapshot::SnapshotChecksums,
        >(&raw)?)
    } else {
        None
    };
    copy_snapshot_into_place_verified(snapshot_dir, target, checksums.as_ref())
}

/// [`copy_snapshot_into_place`] with the checksums verification already
/// accepted (or `None` for a snapshot with no checksum file): the caller that
/// verified the snapshot hands its map in rather than letting this function
/// re-read a file that could have changed in between.
fn copy_snapshot_into_place_verified(
    snapshot_dir: &std::path::Path,
    target: &std::path::Path,
    verified_checksums: Option<&crate::storage::snapshot::SnapshotChecksums>,
) -> anyhow::Result<()> {
    let pid = std::process::id();
    let appended = |base: &std::path::Path, suffix: &str| {
        let mut os = base.as_os_str().to_os_string();
        os.push(suffix);
        std::path::PathBuf::from(os)
    };

    // Which name(s) the snapshot's WAL belongs under (#209). Version 1 has no
    // role and its WAL was the active `.wal`; version 2 requires the role and
    // is the only one that can express a mixed pair. Reading the rules here as
    // well as in `verify_snapshot` keeps a direct caller from restoring a
    // snapshot the verifier would refuse.
    let (version, wal_kind) = snapshot_version_and_wal_kind(snapshot_dir)?;
    if !crate::storage::snapshot::snapshot_version_supported(version) {
        return Err(anyhow::anyhow!(
            "unsupported snapshot format version {}; this build reads version {} and legacy version {}",
            version,
            crate::storage::snapshot::SNAPSHOT_VERSION,
            crate::storage::snapshot::SNAPSHOT_VERSION_LEGACY
        ));
    }
    let legacy = version == crate::storage::snapshot::SNAPSHOT_VERSION_LEGACY;
    if legacy && wal_kind.as_deref() == Some(crate::storage::snapshot::WAL_KIND_BOTH) {
        return Err(anyhow::anyhow!(
            "version {} snapshot claims wal_kind \"both\", which only format version {} can express; a v1 reader would verify it and drop the frozen side",
            crate::storage::snapshot::SNAPSHOT_VERSION_LEGACY,
            crate::storage::snapshot::SNAPSHOT_VERSION
        ));
    }
    if !legacy && wal_kind.is_none() {
        return Err(anyhow::anyhow!(
            "version {} snapshot records no wal_kind; version {} manifests must record active, frozen, both or none",
            version,
            crate::storage::snapshot::SNAPSHOT_VERSION
        ));
    }
    let declares_both = wal_kind.as_deref() == Some(crate::storage::snapshot::WAL_KIND_BOTH);
    let wal_suffix = match wal_kind.as_deref() {
        Some(crate::storage::snapshot::WAL_KIND_FROZEN) => ".wal.checkpoint",
        Some(crate::storage::snapshot::WAL_KIND_NONE) => "",
        _ => ".wal",
    };
    let snapshot_wal = snapshot_dir.join("ladybug.store.wal");
    let snapshot_checkpoint_wal = snapshot_dir.join("ladybug.store.wal.checkpoint");
    // #209 (Codex P2): `none` promises no WAL member. Refuse it before staging
    // instead of restoring the store and silently leaving the WAL out.
    if wal_kind.as_deref() == Some(crate::storage::snapshot::WAL_KIND_NONE) && snapshot_wal.exists()
    {
        return Err(anyhow::anyhow!(
            "the snapshot records wal_kind \"none\" but carries ladybug.store.wal; refusing to restore a WAL the manifest says does not exist",
        ));
    }
    if declares_both && !snapshot_wal.exists() {
        return Err(anyhow::anyhow!(
            "the snapshot records wal_kind \"both\" but carries no active ladybug.store.wal"
        ));
    }
    if declares_both && !snapshot_checkpoint_wal.exists() {
        return Err(anyhow::anyhow!(
            "the snapshot records wal_kind \"both\" but carries no frozen ladybug.store.wal.checkpoint"
        ));
    }
    if !declares_both && snapshot_checkpoint_wal.exists() {
        return Err(anyhow::anyhow!(
            "the snapshot carries ladybug.store.wal.checkpoint but its wal_kind is {:?}; a mixed pair is recorded as \"both\"",
            wal_kind
        ));
    }

    // (snapshot member, target path) for every file the restore may place.
    let mut members: Vec<(std::path::PathBuf, std::path::PathBuf)> =
        vec![(snapshot_dir.join("ladybug.store"), target.to_path_buf())];
    if !wal_suffix.is_empty() {
        members.push((snapshot_wal.clone(), appended(target, wal_suffix)));
    }
    if declares_both {
        members.push((snapshot_checkpoint_wal, appended(target, ".wal.checkpoint")));
    }
    members.push((
        snapshot_dir.join("ladybug.store.store-state.json"),
        crate::model_choice::store_state_path(target),
    ));
    members.push((
        snapshot_dir.join("ladybug.store.shadow"),
        appended(target, ".shadow"),
    ));
    members.push((
        snapshot_dir.join("ladybug.store.pinned.tmp"),
        appended(target, ".pinned.tmp"),
    ));

    // Every companion name the target could hold, whether or not this
    // snapshot produces it: stale siblings of the wrong role, or from an
    // older store, must not survive the commit.
    // Step A0: refuse a directory at any companion path BEFORE touching
    // anything. remove_file/rename cannot succeed there, so the commit would
    // fail partway and leave the target half-committed.
    for suffix in RESTORE_COMPANION_SUFFIXES {
        let path = appended(target, suffix);
        if path.is_dir() {
            return Err(anyhow::anyhow!(
                "the restore target's {} path is a directory: {}",
                suffix,
                path.display()
            ));
        }
    }

    // Step A: stage every member the snapshot carries inside a private
    // staging directory beside the target.
    //
    // On Unix the directory is created 0700, so another account cannot list,
    // add or replace entries inside it; non-Unix platforms have no equivalent
    // mode and rely on the same-account trust boundary (J-10). That is not a
    // complete defence against a same-account actor, who can still mutate the
    // directory or its files; what bounds that window is Step A1: the
    // checksums were verified from the snapshot before the copy, the staged
    // bytes are hashed through a held handle, and the installed entry must be
    // that same inode or the restore rolls back (J-1). The staging directory
    // is created by this restore and removed as a whole on failure; nothing
    // outside it is ever removed, and no pre-existing entry is unlinked or
    // written through. Entries a same-account actor places inside it are
    // removed with it, which is the honest bound of that guarantee (J-9).
    //
    // The name is built from OsString, not a UTF-8 format: a target whose
    // final component is not valid UTF-8 must still restore (J-6).
    let Some(target_name) = target.file_name() else {
        return Err(anyhow::anyhow!(
            "cannot stage a restore for a target without a file name: {}",
            target.display()
        ));
    };
    let stage_parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    let stage_prefix = restore_stage_prefix(target_name);
    // A fresh random-named directory per restore: dead leftovers are swept,
    // but nothing pre-existing is deleted or reused, so a planted entry can
    // neither wedge the restore nor be written into (J-3, J-4, J-5).
    let stage_dir = create_restore_stage_dir(stage_parent, &stage_prefix, pid)?;
    // The marker is what makes a later reclaim possible: without it the
    // directory is indistinguishable from a planted one. It is synced along
    // with its directory, so a crash right after cannot leave a durable stage
    // whose marker was lost (P3-3).
    let marked = (|| -> std::io::Result<()> {
        use std::io::Write;
        let marker_path = stage_dir.join(RESTORE_STAGE_MARKER);
        let mut marker = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&marker_path)?;
        marker.write_all(pid.to_string().as_bytes())?;
        marker.sync_all()?;
        #[cfg(unix)]
        std::fs::File::open(&stage_dir)?.sync_all()?;
        Ok(())
    })();
    if let Err(e) = marked {
        let _ = std::fs::remove_dir_all(&stage_dir);
        forget_live_stage(&stage_dir);
        return Err(e.into());
    }

    struct StagedMember {
        from: std::path::PathBuf,
        dest: std::path::PathBuf,
        stage: std::path::PathBuf,
        /// Set by Step A1: the open handle pins the hashed inode and the
        /// metadata is its identity, both checked again after the rename.
        verified: Option<(std::fs::File, std::fs::Metadata)>,
    }

    let mut staged: Vec<StagedMember> = Vec::new();
    for (index, (from, to)) in members.iter().enumerate() {
        // A dangling symlink is present, not absent: `exists()` follows the
        // link and would silently skip it, while `symlink_metadata` sees the
        // entry and lets the nofollow staging primitive reject it (J-14).
        // Only NotFound means absent (P3-5): an unreadable parent or an I/O
        // error is reported, never skipped as if the member were gone.
        if index > 0 {
            match from.symlink_metadata() {
                Ok(_) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(err) => {
                    let _ = std::fs::remove_dir_all(&stage_dir);
                    forget_live_stage(&stage_dir);
                    return Err(anyhow::anyhow!(
                        "could not inspect {} before restore: {err}",
                        from.display()
                    ));
                }
            }
        }
        let stage = stage_dir.join(format!("member-{index}"));
        if let Err(e) = stage_snapshot_member(from, &stage) {
            // Remove only our own directory. The member that was refused is
            // left untouched: nothing at a stage path is ever unlinked.
            let _ = std::fs::remove_dir_all(&stage_dir);
            forget_live_stage(&stage_dir);
            return Err(e.into());
        }
        staged.push(StagedMember {
            from: from.clone(),
            dest: to.clone(),
            stage,
            verified: None,
        });
    }

    // Step A1: hash every staged copy through an open handle and, when the
    // caller verified the snapshot, compare that hash with the checksums
    // verification already accepted (passed in, never re-read from the
    // snapshot directory: J-11). The handle is kept so the commit can prove it
    // installs the inode that was hashed (J-1). A member changed (or swapped)
    // between verification and staging would otherwise be installed as bytes
    // that were never verified.
    let staged_check = (|| -> anyhow::Result<()> {
        for member in staged.iter_mut() {
            let name = member
                .from
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let (actual, handle, identity) = hash_staged_file(&member.stage)
                .map_err(|e| anyhow::anyhow!("could not hash the staged {name}: {e}"))?;
            if let Some(checksums) = verified_checksums {
                let expected: Option<&String> = match name.as_str() {
                    "ladybug.store" => Some(&checksums.ladybug_store_sha256),
                    "ladybug.store.wal" => checksums.wal_sha256.as_ref(),
                    "ladybug.store.wal.checkpoint" => checksums.wal_checkpoint_sha256.as_ref(),
                    "ladybug.store.store-state.json" => checksums.store_state_sha256.as_ref(),
                    "ladybug.store.shadow" => checksums.shadow_sha256.as_ref(),
                    "ladybug.store.pinned.tmp" => checksums.pinned_sha256.as_ref(),
                    _ => None,
                };
                let Some(expected) = expected else {
                    return Err(anyhow::anyhow!(
                        "the staged {name} has no recorded checksum to verify against; a snapshot member with no verified checksum must not be installed"
                    ));
                };
                if actual != *expected {
                    return Err(anyhow::anyhow!(
                        "the staged {name} does not match the verified snapshot checksum (expected {expected}, got {actual}); the snapshot member changed after verification, refusing to install unverified bytes"
                    ));
                }
            }
            member.verified = Some((handle, identity));
        }
        Ok(())
    })();
    if let Err(e) = staged_check {
        let _ = std::fs::remove_dir_all(&stage_dir);
        forget_live_stage(&stage_dir);
        return Err(e);
    }

    // Step A2: stash any pre-existing companion inside our private staging
    // directory so the commit can replace it or drop it, and a refused commit
    // can put it back. The stash lives beside the creator marker, not at a
    // predictable sibling path: a swapped-in entry cannot be installed by the
    // rollback, and a crash leaves it where the next restore's sweep can
    // reclaim it (J-2).
    let mut stashed: Vec<(std::path::PathBuf, std::path::PathBuf)> = Vec::new();
    for (index, suffix) in RESTORE_COMPANION_SUFFIXES.iter().enumerate() {
        let path = appended(target, suffix);
        // symlink_metadata, not exists: a dangling symlink companion is an
        // entry to move aside too, and rename moves the link, not its target.
        // Only NotFound means absent (P3-5): an unreadable parent is an error.
        match path.symlink_metadata() {
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => {
                if !restore_stashed_companions(&stashed, &stage_dir) {
                    eprintln!("{}", retained_stage_warning(&stage_dir));
                }
                return Err(anyhow::anyhow!(
                    "could not inspect the existing {} before restore: {}",
                    suffix,
                    err
                ));
            }
        }
        let prev = stage_dir.join(format!("stash-{index}"));
        #[cfg(test)]
        restore_commit_hook::hit(stage_parent, "before_stash", index, &prev);
        if let Err(e) = std::fs::rename(&path, &prev) {
            if !restore_stashed_companions(&stashed, &stage_dir) {
                eprintln!("{}", retained_stage_warning(&stage_dir));
            }
            return Err(anyhow::anyhow!(
                "could not move the existing {} out of the way: {}",
                suffix,
                e
            ));
        }
        stashed.push((prev, path));
    }

    // Step B: commit the staged set with full rollback on error.
    let rollback = |committed: usize| {
        // Remove any target files created by a partial commit.
        for (index, member) in staged.iter().take(committed).enumerate() {
            remove_installed_member_if_ours(
                &member.dest,
                member.verified.as_ref().map(|(_, m)| m),
                member.verified.as_ref().map(|(h, _)| h),
                &stage_dir,
                index,
            );
        }
        // Restore stashed companions, if any. A foreign replacement at a
        // companion path wins: keep its stash and the stage dir that holds it.
        if !restore_stashed_companions(&stashed, &stage_dir) {
            eprintln!("{}", retained_stage_warning(&stage_dir));
        }
    };

    // The journal opens with the intended set size: a journal that does not
    // account for every member can be undone but never rolled forward (P2-6).
    if let Err(e) = append_restore_journal(&stage_dir, &format!("set {}", staged.len())) {
        rollback(0);
        return Err(anyhow::anyhow!(
            "could not open the restore commit journal: {e}; rolling the restore back"
        ));
    }
    for (index, member) in staged.iter().enumerate() {
        // Journal the member before its rename: a crash between renames is
        // then completable by the next restore instead of leaving a mixed set
        // with no record of what was intended (P2-6). The identity recorded is
        // the hashed one, so replay can tell our staged inode from a foreign
        // entry at either path.
        let identity = member
            .verified
            .as_ref()
            .map(|(_, meta)| JournalIdentity::of(meta));
        if let Some(identity) = identity {
            let Some(slot) = restore_journal_slot(target, &member.dest) else {
                rollback(index);
                return Err(anyhow::anyhow!(
                    "the staged {} is not part of the restore set; rolling the restore back",
                    member.dest.display()
                ));
            };
            if let Err(e) = append_restore_journal(
                &stage_dir,
                &format!("m {index} {} {}", slot.code(), identity.encode()),
            ) {
                rollback(index);
                return Err(anyhow::anyhow!(
                    "could not journal the restore commit: {e}; rolling the restore back"
                ));
            }
        }
        #[cfg(test)]
        restore_commit_hook::hit(stage_parent, "before_install", index, &member.dest);
        if let Err(e) = std::fs::rename(&member.stage, &member.dest) {
            rollback(index);
            return Err(anyhow::anyhow!(
                "could not move the staged {} into place: {}",
                member.dest.display(),
                e
            ));
        }
        // The rename installs whatever the path named at that instant. Prove
        // it is the inode that was hashed (and checksum-verified) before
        // declaring it installed; a swap rolls the whole set back (J-1).
        if let Some((handle, identity)) = &member.verified {
            // Validate the installed path against the metadata captured at
            // hashing time, never a fresh handle.metadata(): an in-place
            // rewrite after hashing keeps the same inode, so only the saved
            // identity still describes the bytes that were hashed. The open
            // handle then confirms the installed entry is the inode it pins.
            let installed_matches = std::fs::symlink_metadata(&member.dest)
                .ok()
                .map(|installed| same_moved_identity(identity, &installed))
                .unwrap_or(false)
                && handle
                    .metadata()
                    .ok()
                    .map(|pinned| same_pinned_identity(identity, &pinned))
                    .unwrap_or(false);
            if !installed_matches {
                rollback(index + 1);
                return Err(anyhow::anyhow!(
                    "the staged {} was replaced before it could be installed; rolling the restore back",
                    member.dest.display()
                ));
            }
        }
        // The rename landed and was verified: record it, so replay completes
        // rather than re-checks this member (P2-6).
        if identity.is_some()
            && let Err(e) = append_restore_journal(&stage_dir, &format!("i {index}"))
        {
            rollback(index + 1);
            return Err(anyhow::anyhow!(
                "could not record the installed restore member: {e}; rolling the restore back"
            ));
        }
        #[cfg(test)]
        restore_commit_hook::hit(stage_parent, "installed", index, &member.dest);
    }

    // Step B1: make the renames durable before reporting success (J-12). The
    // staged file contents were synced at copy time; the directory entries
    // need the parent directory synced too. Non-Unix platforms have no
    // directory fsync, and their staging protection is documented as weaker.
    #[cfg(unix)]
    {
        let sync = std::fs::File::open(stage_parent).and_then(|dir| dir.sync_all());
        if let Err(e) = sync {
            rollback(staged.len());
            // The rollback renames are directory changes of their own: sync
            // them too, or a crash can replay the failed commit (P3-1).
            let _ = std::fs::File::open(stage_parent).and_then(|dir| dir.sync_all());
            return Err(anyhow::anyhow!(
                "could not make the restored store durable: {e}"
            ));
        }
    }

    // Step C: the commit succeeded; the stashed companions are now
    // superseded by the new set, so discard them.
    for (prev, _) in &stashed {
        let _ = std::fs::remove_file(prev);
    }
    // The staging directory is empty once every member is renamed into place.
    let _ = std::fs::remove_dir_all(&stage_dir);
    forget_live_stage(&stage_dir);
    // The Step C deletions and the stage removal are directory changes too:
    // sync once more so a crash cannot replay discarded companions after a
    // reported success (P3-1).
    #[cfg(unix)]
    if let Err(e) = std::fs::File::open(stage_parent).and_then(|dir| dir.sync_all()) {
        tracing::warn!(
            "could not sync {} after discarding restore stashes: {e}",
            stage_parent.display()
        );
    }
    Ok(())
}

/// Restore a snapshot into a new target and return the namespaces it holds.
///
/// The target's store lock is taken after the parent directory exists and
/// before the destination is re-checked, and it is held through the copy, the
/// post-install verification open, and the namespace listing. A concurrent
/// daemon or CLI command therefore cannot observe a half-restored store: the
/// database, its WAL under the snapshot's role, the checkpoint shadow and
/// pinned marker, and the store-state provenance sidecar are all installed
/// while the lock is held.
async fn restore_snapshot_into(
    dir: &std::path::Path,
    target: &std::path::Path,
) -> anyhow::Result<Vec<String>> {
    let snapshot = dir.join("ladybug.store");
    if !snapshot.exists() {
        return Err(anyhow::anyhow!(
            "{:?} does not look like a snapshot: no ladybug.store inside it.",
            dir
        ));
    }
    // The verified checksum map is carried into the copy: re-reading
    // checksums.json after verification would let a changed file be treated
    // as verified (J-11).
    let verified_checksums = match ensure_snapshot_verified(dir) {
        Ok(checksums) => checksums,
        Err(e) => {
            return Err(anyhow::anyhow!("Snapshot verification failed: {}", e));
        }
    };
    // Resolved before the copy so a bad configuration leaves the target
    // untouched instead of parking a database no later step can open.
    let dimensions = embed::configured_dimensions()?;
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // Taken before the destination re-check and held to the end of this
    // function: the whole install is one locked window.
    let Some(_lock) = try_take_store_lock(target)? else {
        return Err(anyhow::anyhow!(
            "another NeuroStrata process is using {:?}; refusing to restore into a store in use",
            target
        ));
    };
    #[cfg(test)]
    restore_test_barrier::hit(target, "locked");
    // A crashed restore may have left a journaled commit beside this target.
    // Recover it now, under the lock, before the existence refusal decides:
    // a completed set is kept, a partial one is undone back to its exact
    // pre-restore state (P2-6).
    if let Some(name) = target.file_name() {
        let parent = target
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| std::path::Path::new("."));
        sweep_dead_stage_dirs(parent, &restore_stage_prefix(name));
    }
    if target.exists() {
        return Err(anyhow::anyhow!(
            "{:?} already exists, and restoring into it would mean replacing what it holds. Restore into a new path instead: neurostrata-mcp restore <backup-dir> --into <new-db-path>",
            target
        ));
    }

    copy_snapshot_into_place_verified(dir, target, verified_checksums.as_ref())?;
    #[cfg(test)]
    restore_test_barrier::hit(target, "installed");

    // The verification window opens here: the lock must still be held when
    // the verification open and namespace listing run below, not only at
    // the moment the copy finished. The barrier lets the test probe the
    // lock at exactly this phase boundary.
    #[cfg(test)]
    restore_test_barrier::hit(target, "verifying");

    // Opened only after the copy, to verify the restored store reads back and
    // to report what it holds, all while the lock is still held.
    let vector_store: Arc<dyn VectorStore> =
        match LadybugStore::new(target.to_string_lossy().to_string(), dimensions) {
            Ok(store) => Arc::new(store),
            Err(e) => {
                // The snapshot verified, but the store it placed will not open.
                // Leaving it at the target would park an unopenable store where
                // a live one was expected, so roll the copy back entirely (issue
                // #87); the snapshot itself is untouched and the restore can be
                // retried.
                roll_back_failed_restore(target);
                return Err(e);
            }
        };

    let namespaces = match vector_store.list_namespaces().await {
        Ok(n) => n,
        Err(e) => {
            tracing::warn!("restore list_namespaces check failed: {e}");
            Vec::new()
        }
    };
    Ok(namespaces)
}

/// Remove the database and every companion a failed restore may have
/// installed, in either WAL role plus the checkpoint state (#209): a failed
/// restore leaves the target absent rather than parking an unopenable partial
/// set.
fn roll_back_failed_restore(target: &std::path::Path) {
    let _ = std::fs::remove_file(target);
    for suffix in [".wal", ".wal.checkpoint", ".shadow", ".pinned.tmp"] {
        let mut companion = target.as_os_str().to_os_string();
        companion.push(suffix);
        let _ = std::fs::remove_file(std::path::PathBuf::from(companion));
    }
    let _ = std::fs::remove_file(crate::model_choice::store_state_path(target));
}

/// A test-only rendezvous inside [`restore_snapshot_into`]: it marks a phase
/// and blocks until the test releases it, so the test can inspect the target
/// (and probe its lock) while the restore still owns it. `cfg(test)` keeps it
/// out of production builds.
#[cfg(test)]
mod restore_test_barrier {
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    static ARMED: Mutex<Option<(PathBuf, PathBuf)>> = Mutex::new(None);

    pub(super) fn arm(target: &Path, root: &Path) {
        *ARMED.lock().unwrap_or_else(|e| e.into_inner()) =
            Some((target.to_path_buf(), root.to_path_buf()));
    }

    pub(super) fn disarm() {
        *ARMED.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    pub(super) fn hit(target: &Path, phase: &str) {
        let armed = {
            let armed = ARMED.lock().unwrap_or_else(|e| e.into_inner());
            armed.clone()
        };
        let Some((armed_target, root)) = armed else {
            return;
        };
        if armed_target != target {
            return;
        }
        let entered = root.join(format!("restore-{phase}-entered"));
        let release = root.join(format!("restore-{phase}-release"));
        std::fs::write(&entered, b"entered").expect("write the restore barrier marker");
        let deadline = Instant::now() + Duration::from_secs(15);
        while !release.exists() {
            assert!(
                Instant::now() < deadline,
                "the restore lock test never released the {phase} barrier"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

/// A test-only side-effect hook inside the restore commit loop, armed per
/// target root so concurrently running tests cannot interfere. `cfg(test)`
/// keeps it out of production builds.
#[cfg(test)]
mod restore_commit_hook {
    use std::path::{Path, PathBuf};
    use std::sync::{Mutex, OnceLock};

    type Hook = Box<dyn FnMut(&str, usize, &Path) + Send>;

    fn hooks() -> &'static Mutex<Vec<(PathBuf, Hook)>> {
        static HOOKS: OnceLock<Mutex<Vec<(PathBuf, Hook)>>> = OnceLock::new();
        HOOKS.get_or_init(|| Mutex::new(Vec::new()))
    }

    pub(super) fn arm(root: &Path, hook: impl FnMut(&str, usize, &Path) + Send + 'static) {
        hooks()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((root.to_path_buf(), Box::new(hook)));
    }

    pub(super) fn disarm(root: &Path) {
        hooks()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|(armed_root, _)| armed_root != root);
    }

    pub(super) fn hit(root: &Path, phase: &str, index: usize, path: &Path) {
        let mut hooks = hooks().lock().unwrap_or_else(|e| e.into_inner());
        for (armed_root, hook) in hooks.iter_mut() {
            if root.starts_with(armed_root) {
                hook(phase, index, path);
            }
        }
    }
}

/// The format version and WAL role a snapshot recorded in its manifest
/// (#209).
///
/// Version 1 (legacy, and a directory with no manifest at all — which
/// `ensure_snapshot_verified` refuses on the real restore path anyway) has no
/// `wal_kind`; its WAL member is the active `<db>.wal`. Version 2 requires the
/// role, because only v2 can express a mixed pair.
fn snapshot_version_and_wal_kind(
    snapshot_dir: &std::path::Path,
) -> anyhow::Result<(u32, Option<String>)> {
    let manifest_path = snapshot_dir.join("manifest.json");
    if !manifest_path.exists() {
        return Ok((crate::storage::snapshot::SNAPSHOT_VERSION_LEGACY, None));
    }
    let raw = std::fs::read_to_string(&manifest_path).map_err(|e| {
        anyhow::anyhow!(
            "could not read the snapshot manifest {:?} to learn its WAL role: {}",
            manifest_path,
            e
        )
    })?;
    let manifest: serde_json::Value = serde_json::from_str(&raw)?;
    let version = manifest
        .get("version")
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as u32;
    Ok((
        version,
        manifest
            .get("wal_kind")
            .and_then(|v| v.as_str())
            .map(str::to_string),
    ))
}

/// Install the process-wide `tracing` subscriber on stderr.
///
/// Stdout is the MCP stdio channel: a log line there would corrupt the
/// protocol, so every event goes to stderr. Installed as the first thing
/// `main` does, before the runtime and every mode dispatch, so the daemon,
/// the stdio proxy, and every CLI command share one subscriber. A second
/// install (an embedded caller, a re-exec'd helper) is a no-op rather than a
/// panic.
fn init_tracing() {
    init_tracing_with_writer(std::io::stderr);
}

/// Install the global subscriber over `writer`. Production passes
/// `std::io::stderr` (see [`init_tracing`]); the tests pass a capture
/// buffer in the same slot, so they exercise this global installation —
/// the subscriber a bare `tracing::info!` in production code actually
/// dispatches to — rather than a one-off `with_default` subscriber.
/// A second install is a no-op rather than a panic: the global default
/// can only be set once per process.
fn init_tracing_with_writer<W>(writer: W)
where
    W: for<'a> tracing_subscriber::fmt::MakeWriter<'a> + Send + Sync + 'static,
{
    let subscriber = tracing_fmt_subscriber(writer, tracing_env_filter());
    let _ = tracing::subscriber::set_global_default(subscriber);
}

/// The startup filter: `RUST_LOG` when it parses, `info` otherwise. An
/// unparsable value is an operator typo, not a reason to brick startup or to
/// go silent.
fn tracing_env_filter() -> tracing_subscriber::EnvFilter {
    tracing_subscriber::EnvFilter::try_from_env("RUST_LOG")
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"))
}

/// The fmt subscriber over an arbitrary writer: production passes
/// `std::io::stderr`; the tests pass a capture buffer in the same slot. ANSI
/// is off so a captured or redirected log stays plain text.
fn tracing_fmt_subscriber<W>(
    writer: W,
    filter: tracing_subscriber::EnvFilter,
) -> impl tracing::Subscriber + Send + Sync + 'static
where
    W: for<'a> tracing_subscriber::fmt::MakeWriter<'a> + Send + Sync + 'static,
{
    tracing_subscriber::fmt()
        .with_writer(writer)
        .with_ansi(false)
        .with_env_filter(filter)
        .finish()
}

fn main() -> anyhow::Result<()> {
    init_tracing();
    // #414: megabyte pool settings are not accepted anywhere; fail before
    // hooks, daemon start, or database open with the exact byte replacement.
    config::reject_legacy_pool_env()?;
    let runtime = runtime()?;
    runtime.block_on(run())
}

/// The daemon's pre-serving startup order: attest the store with `init`,
/// eagerly reconcile the ontology catalog, then run `serve`.
///
/// Any failure before `serve` returns it without starting a listener, so a
/// daemon never serves a store whose schema or ontology projections are
/// half-ready. Extracted so the order itself is testable over a real store.
pub(crate) async fn start_store_before_serving<T, F, Fut>(
    store: &LadybugStore,
    serve: F,
) -> anyhow::Result<T>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<T>>,
{
    store.init("global").await?;
    store.reconcile_ontology_catalog_on_startup().await?;
    serve().await
}

/// Archives through the same handler the tool surface calls, as the trusted
/// local principal: the CLI has no request scope of its own, and an unscoped
/// handler would resolve `anonymous` and refuse rows the configured principal
/// may write. Strict ReBAC still wins -- `current_authenticated_principal`
/// answers `anonymous` there, so the handler keeps failing closed.
async fn archive_from_cli(
    namespace: &str,
    id: &str,
    vector_store: Arc<dyn VectorStore>,
) -> crate::handlers::archive_memory::ArchiveOutcome {
    // A CLI archive only runs with no daemon (a running one holds the
    // database), so this bus has no subscribers and the pulse is counted by
    // nobody. The write is what was asked for.
    let bus = Arc::new(crate::events::ThalamicBus::new(daemon::BUS_CAPACITY));
    let arguments = serde_json::json!({ "namespace": namespace, "id": id });
    crate::server::with_authenticated_principal(
        &crate::rebac::current_authenticated_principal(),
        crate::handlers::archive_memory::archive_memory(arguments, vector_store, bus),
    )
    .await
}

async fn run() -> anyhow::Result<()> {
    let cli = Cli::parse();

    // This config-only command must not probe, start, or stop a daemon, and it
    // must not construct an embedder or open the database.
    if let Some(Commands::ProjectContext { action }) = cli.command.as_ref() {
        let config_path = Config::default_path()?;
        if !config_path.exists() {
            Config::from_default_path()?;
        }
        println!("{}", dispatch_project_context(action, &config_path)?);
        return Ok(());
    }

    // Run by every git hook: answer at once, without probing or starting a
    // daemon and without opening the database.
    if let Some(Commands::Namespace { action }) = cli.command.as_ref() {
        match action {
            NamespaceCommands::Resolve { dir, pushed } => {
                let dir = match dir {
                    Some(d) => d.clone(),
                    None => std::env::current_dir()?,
                };
                if *pushed {
                    use std::io::Read as _;
                    let mut stdin = String::new();
                    std::io::stdin().read_to_string(&mut stdin)?;
                    // An unparseable stdin line exits 1 like an unreadable
                    // marker: the hook blocks rather than gate without a ref.
                    let namespaces = crate::task::push_namespaces::parse_pre_push_stdin(&stdin)
                        .and_then(|refs| {
                            crate::task::push_namespaces::namespaces_for_push(&dir, &refs)
                        });
                    match namespaces {
                        Ok(namespaces) => {
                            for namespace in namespaces {
                                println!("{namespace}");
                            }
                        }
                        Err(msg) => {
                            eprintln!("error: {msg}");
                            std::process::exit(1);
                        }
                    }
                    return Ok(());
                }
                // Fail closed: a missing directory, a project marker or a
                // harness config that cannot be read, or no usable namespace
                // exits non-zero, and the pre-push hook blocks the push.
                let resolved = match crate::task::harness_plugins::resolve_namespace(&dir) {
                    Ok(resolved) => resolved,
                    Err(e) => {
                        eprintln!("error: namespace resolve: {e}");
                        std::process::exit(1);
                    }
                };
                // A marker decides the namespace on its own; the harness
                // configs' disagreement does not change the answer then.
                let configs = &resolved.configs;
                if resolved.source != crate::task::harness_plugins::NamespaceSource::Marker
                    && configs.iter().any(|(_, ns)| *ns != configs[0].1)
                {
                    let listed: Vec<String> = configs
                        .iter()
                        .map(|(harness, ns)| format!("{harness}={ns}"))
                        .collect();
                    eprintln!(
                        "warning: harness configs name different namespaces ({}); using {}",
                        listed.join(", "),
                        configs[0].1
                    );
                }
                println!("{}", resolved.namespace);
            }
        }
        return Ok(());
    }

    // One resolver decision for the whole process: the daemon entry, CLI
    // client paths, MCP proxy, and setup health checks all read this.
    crate::daemon_addr::install(cli.addr.as_deref())?;

    // `root show` and `root audit` are read-only: they ask an answering daemon
    // or open a free store, never start a daemon and never write (so they run
    // before the crash breadcrumb too). `root set` writes through the daemon
    // when one answers, else opens the store itself; it never starts one.
    if let Some(Commands::Root { action }) = cli.command.as_ref() {
        match action {
            RootCommands::Show { dir } => {
                let cwd = std::env::current_dir()?;
                let dir = dir.as_ref().map(|d| cwd.join(d)).unwrap_or(cwd);
                if !dir.exists() {
                    anyhow::bail!("{} does not exist", dir.display());
                }
                let dir = dunce::canonicalize(&dir).unwrap_or(dir);
                let folder = match dir.parent() {
                    Some(parent) if dir.is_file() => parent.to_path_buf(),
                    _ => dir.clone(),
                };
                let found = crate::root_marker::find_root_marker(&folder);
                // Without a marker the namespace is the one `namespace resolve`
                // gives; when that fails, say why instead of guessing one.
                let namespace = match &found {
                    Ok(Some(found)) => Ok(found.config.namespace.clone()),
                    _ => crate::task::harness_plugins::resolve_namespace(&folder)
                        .map(|resolved| resolved.namespace)
                        .map_err(|e| e.to_string()),
                };
                let (namespace, cached) = match namespace {
                    Ok(ns) => {
                        let cached = root_show_cached_root(probe_daemon().await, &ns).await;
                        (ns, cached)
                    }
                    Err(why) => (
                        format!("unknown ({why})"),
                        crate::root_marker::CachedRoot::Unknown(
                            "no namespace to look it up for".to_string(),
                        ),
                    ),
                };
                let bindings = root_show_bindings();
                println!(
                    "{}",
                    crate::root_marker::format_root_show(
                        &folder, &found, &namespace, &cached, &bindings
                    )
                );
            }
            RootCommands::Audit {
                dir,
                namespace,
                for_root,
                json,
            } => {
                let code =
                    run_root_audit(dir.as_ref(), namespace.as_deref(), for_root.as_ref(), *json)
                        .await?;
                if code != 0 {
                    std::process::exit(code);
                }
            }
            RootCommands::Set {
                dir,
                namespace,
                source_id,
                replace,
                force,
            } => {
                let cwd = std::env::current_dir()?;
                let args = crate::root_marker::RootSetArgs {
                    dir: cwd.join(dir),
                    namespace: namespace.clone(),
                    source_id: source_id.clone(),
                    replace: *replace,
                    force: *force,
                };
                match run_root_set(&args).await {
                    Ok(lines) => {
                        for line in lines {
                            println!("{line}");
                        }
                    }
                    Err(e) => {
                        eprintln!("ERROR: {e}");
                        std::process::exit(1);
                    }
                }
            }
        }
        return Ok(());
    }

    // The crash breadcrumb, installed before anything long-running so the
    // daemon and the MCP proxy are both covered. A failure here costs a
    // diagnostic, not the run: the handler is never a prerequisite, so the
    // process carries on without it.
    let dir = crash_dir();
    if let Err(e) = crash::install(&dir) {
        eprintln!("crash breadcrumbs are off ({}): {}", dir.display(), e);
    }

    // Check if the daemon is already running at the resolved address
    let probe = probe_daemon().await;

    // Only a daemon that answered gets to hold the database lock as far as the
    // CLI is concerned. Treating silence as "running" would refuse every local
    // command on a machine where an empty port times out rather than refuses.
    let daemon_running = probe == DaemonProbe::Responsive;

    // If no arguments, start standard MCP stdio mode
    if cli.command.is_none() {
        if daemon_running {
            eprintln!("Daemon is already running. Starting MCP proxy...");
            server::start_mcp_proxy(
                server::DaemonOrigin::AlreadyRunning,
                config_db_path().map(std::path::PathBuf::from),
            )
            .await?;
            return Ok(());
        } else {
            // The probe can return Silent (timeout) for a daemon that is alive
            // but briefly not answering -- a restart window, model load, etc.
            // If the lock is held, a daemon exists: do not spawn a second one.
            // Start the proxy immediately so MCP handshake is local; forwarded
            // tool calls will retry until the existing daemon answers.
            // Held means the OS lock, not the file: the daemon leaves the file
            // behind on exit, and treating it as a live daemon meant the proxy
            // waited two minutes and never spawned one.
            let db_path = config_db_path();
            let lock_held = proxy_should_wait_for_daemon(db_path.as_deref());

            if lock_held {
                eprintln!(
                    "NeuroStrata daemon is starting (lock held); starting MCP proxy (handshake local, tool calls will wait for daemon)..."
                );
                let monitor_db_path = db_path.clone();
                let monitor_addr = resolved_daemon_addr();
                tokio::spawn(crate::store::ladybug::in_background(
                    "daemon-lock-monitor",
                    async move {
                        let client = daemon_http_client();
                        let health_url = monitor_addr.health_url();
                        for _ in 0..1200 {
                            // up to 2 minutes
                            let health_ok = client
                                .get(&health_url)
                                .timeout(std::time::Duration::from_millis(500))
                                .send()
                                .await
                                .is_ok();
                            let lock_held_now =
                                proxy_should_wait_for_daemon(monitor_db_path.as_deref());
                            match lock_held_recovery_action(lock_held_now, health_ok) {
                                LockHeldRecoveryAction::Stop => return,
                                LockHeldRecoveryAction::Wait => {}
                            }
                            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                        }
                        eprintln!(
                            "A daemon holds the lock but did not answer within 2 minutes; not spawning a second instance."
                        );
                    },
                ));
                server::start_mcp_proxy(
                    server::DaemonOrigin::StartingElsewhere,
                    db_path.as_deref().map(std::path::PathBuf::from),
                )
                .await?;
                return Ok(());
            }

            eprintln!("NeuroStrata MCP Server initializing...");

            // Spawn the daemon as a detached process
            let resolved_addr = resolved_daemon_addr();
            spawn_detached_daemon(&resolved_addr)?;

            eprintln!(
                "Daemon spawned; starting MCP proxy (handshake local, tool calls will wait for daemon readiness)..."
            );

            // Do not block the MCP handshake on daemon health/model load. The
            // proxy answers initialize/ping/tools/list locally and retries
            // forwarded tool calls within the existing startup budget.
            server::start_mcp_proxy(
                server::DaemonOrigin::SpawnedByUs,
                config_db_path().map(std::path::PathBuf::from),
            )
            .await?;
            return Ok(());
        }
    }

    // An unrecognised first argument used to be run as an external program.
    // That made every typo an execution: `neurostrata-mcp lsit` ran whatever
    // `lsit` resolved to on PATH, and anything that could put a file on the
    // PATH could therefore have it invoked by a mistyped memory command. The
    // capability now needs asking for, by name, through `run` (bead
    // neurostrata-7s8). clap reports anything else as the unknown subcommand
    // it is.

    // Now parse using clap
    if let Some(command) = cli.command {
        // Deferred embedding-model choice: materialization
        // only ever records a pending choice; it is surfaced here, at
        // interactive dispatch, before the command runs — never on the
        // daemon/serving path, and not on the way to shutting down.
        if !matches!(command, Commands::Daemon { .. } | Commands::Shutdown) {
            surface_pending_model_choice();
        }
        match command {
            Commands::Daemon { profile } => {
                if profile {
                    procmem::enable_profile();
                }
                println!("NeuroStrata MCP Server initializing in DAEMON-ONLY mode...");
                let config = Config::from_default_path()?;
                // Pre-flight: refuse a data-bearing store under a
                // commensurably different configured model before the
                // daemon lock is taken, the embedder is built, or the
                // engine opens — a refused start leaves the store
                // byte-untouched. The store-level check on the true
                // serving descriptor remains the authoritative gate.
                crate::model_choice::check_daemon_open_identity(
                    &config.db_path,
                    &crate::embed::config_dir(),
                )?;
                // Taken before the database opens. `shutdown` waits for this lock
                // to be released rather than for the port to close.
                if DAEMON_LOCK.set(take_daemon_lock(&config.db_path)?).is_err() {
                    tracing::debug!("DAEMON_LOCK was already initialized");
                }
                let embedder = build_embedder()?;
                let store = Arc::new(
                    LadybugStore::new(
                        config.db_path.to_string_lossy().to_string(),
                        embedder.dimensions(),
                    )?
                    .with_serving_descriptor(Some(embedder.embedding_descriptor())),
                );
                // Init attests the store, the eager reconcile repairs the
                // ontology catalog, and only then does the daemon serve: a
                // discovery or reconcile error fails startup with no listener.
                start_store_before_serving(&store, || async {
                    let store_handle: Arc<LadybugStore> = Arc::clone(&store);
                    let vector_store: Arc<dyn VectorStore> = store_handle;
                    let outcome = daemon::start_daemon(
                        embedder,
                        vector_store,
                        Some(config.deduplication.clone()),
                    )
                    .await;
                    record_final_checkpoint(&config.db_path, &outcome);
                    outcome
                })
                .await?;
            }
            Commands::Laya { model, out_dir } => {
                let model_id = model.unwrap_or_else(|| "v1.11.1".to_string());
                let target_dir = out_dir.unwrap_or_else(|| "artifacts/laya-bundle".to_string());
                let anchor = laya_trust_anchor_from(&Config::default_path()?)?;
                crate::judgment::laya_onnx::LayaOnnxProvider::fetch_model_with_anchor(
                    &model_id,
                    &target_dir,
                    &anchor,
                )
                .await?;
                println!(
                    "Laya model '{}' fetched and verified to '{}'",
                    model_id, target_dir
                );
            }
            Commands::Learn { action } => match action {
                LearnCommands::Status => {
                    let status = crate::learning::control::load_status(
                        &crate::learning::control::default_learning_dir(),
                    );
                    println!("{}", serde_json::to_string_pretty(&status)?);
                }
                LearnCommands::Pause => {
                    print_learn_control(crate::learning::control::LearningControlRequest {
                        action: crate::learning::control::LearningControlAction::Pause,
                        purge_observations: false,
                    });
                }
                LearnCommands::Resume => {
                    print_learn_control(crate::learning::control::LearningControlRequest {
                        action: crate::learning::control::LearningControlAction::Resume,
                        purge_observations: false,
                    });
                }
                LearnCommands::Rollback => {
                    print_learn_control(crate::learning::control::LearningControlRequest {
                        action: crate::learning::control::LearningControlAction::Rollback,
                        purge_observations: false,
                    });
                }
                LearnCommands::Reset {
                    purge_observations,
                    confirm_purge,
                } => {
                    if purge_observations {
                        let config = Config::load().unwrap();
                        // Hold the lock for the whole offline purge, as the
                        // `--no-open` copy does (#241): a probe that lets go
                        // again would let a daemon start mid-purge.
                        let offline_lock = hold_store_lock(&config.db_path);
                        if offline_lock.is_none() {
                            print_learn_control(crate::learning::control::LearningControlRequest {
                                action: crate::learning::control::LearningControlAction::Reset,
                                purge_observations: true,
                            });
                        } else {
                            let result =
                                crate::learning::control::purge_observations_offline(confirm_purge);
                            match result {
                                Ok(res) => {
                                    println!("{}", serde_json::to_string_pretty(&res).unwrap())
                                }
                                Err(e) => {
                                    eprintln!("{}", e);
                                    std::process::exit(1);
                                }
                            }
                        }
                    } else {
                        print_learn_control(crate::learning::control::LearningControlRequest {
                            action: crate::learning::control::LearningControlAction::Reset,
                            purge_observations,
                        });
                    }
                }
                LearnCommands::Train { version } => {
                    run_learn_train(&version).await?;
                }
            },
            Commands::Run { program, args } => {
                // Deliberate, named, and it never touches the database.
                match std::process::Command::new(&program).args(&args).status() {
                    Ok(status) => std::process::exit(status.code().unwrap_or(1)),
                    Err(e) => {
                        eprintln!("Could not run '{}': {}", program, e);
                        std::process::exit(1);
                    }
                }
            }
            Commands::SynapticMesh { action } => {
                // Real-time transport commands go through the daemon so
                // separate CLI invocations share its long-lived node.
                let forwarded = match &action {
                    crate::synaptic_mesh::SynapticMeshCommands::Up {
                        foreground: false,
                        name,
                        bind,
                        nats_url,
                    } => Some(serde_json::json!({
                        "action": "up",
                        "name": name,
                        "bind": bind,
                        "nats_url": nats_url,
                        "base_root": crate::synaptic_mesh::conventional_base_root().display().to_string(),
                        "node_id": crate::synaptic_mesh::resolve_node_id(),
                    })),
                    crate::synaptic_mesh::SynapticMeshCommands::JoinToken { token } => {
                        Some(serde_json::json!({
                            "action": "join_token",
                            "token": token,
                            "base_root": crate::synaptic_mesh::conventional_base_root().display().to_string(),
                        }))
                    }
                    crate::synaptic_mesh::SynapticMeshCommands::Peers => Some(serde_json::json!({
                        "action": "peers",
                        "base_root": crate::synaptic_mesh::conventional_base_root().display().to_string(),
                        "node_id": crate::synaptic_mesh::resolve_node_id(),
                    })),
                    _ => None,
                };
                if let Some(req) = forwarded {
                    let addr = resolved_daemon_addr();
                    let url = addr.url("/mesh/realtime");
                    let res = daemon_http_client()
                        .post(&url)
                        .headers(daemon_auth_headers(false))
                        .json(&req)
                        .timeout(BUS_METRICS_TIMEOUT)
                        .send()
                        .await;
                    match res {
                        Ok(resp) if resp.status().is_success() => {
                            let body = resp.text().await.unwrap_or_default();
                            let parsed: serde_json::Value =
                                serde_json::from_str(&body).unwrap_or(serde_json::Value::Null);
                            if parsed.get("token").and_then(|v| v.as_str()).is_some() {
                                println!(
                                    "neuromesh up: {} | bind: {} | token: {}",
                                    parsed["mesh_id"].as_str().unwrap_or(""),
                                    parsed["bind"].as_str().unwrap_or(""),
                                    parsed["token"].as_str().unwrap_or("")
                                );
                            } else if let Some(line) =
                                parsed.get("status_line").and_then(|v| v.as_str())
                            {
                                println!("{line}");
                            } else if parsed.get("mesh_id").is_some() {
                                println!(
                                    "joined neuromesh: {} (bind: {})",
                                    parsed["mesh_id"].as_str().unwrap_or(""),
                                    parsed["bind"].as_str().unwrap_or("")
                                );
                            } else {
                                println!("{body}");
                            }
                            if matches!(action, crate::synaptic_mesh::SynapticMeshCommands::Peers) {
                                return Ok(());
                            }
                        }
                        Ok(resp) => {
                            let status = resp.status();
                            let body = resp.text().await.unwrap_or_default();
                            anyhow::bail!(
                                "POST /mesh/realtime answered {} at {}: {} (is the daemon running and current?)",
                                status.as_u16(),
                                addr.addr(),
                                body
                            );
                        }
                        Err(e) => {
                            anyhow::bail!(
                                "could not reach the NeuroStrata daemon at {} for /mesh/realtime: {} — start it with `neurostrata-mcp daemon` (or use --foreground to run a local node)",
                                addr.addr(),
                                e
                            );
                        }
                    }
                    if !matches!(action, crate::synaptic_mesh::SynapticMeshCommands::Peers) {
                        return Ok(());
                    }
                }
                // Also never touches the database: the mesh is a standalone
                // git repo the daemon owns. Call-site ambient resolution is
                // legal HERE (cwd is what a CLI means by "this project"),
                // which is exactly why it is resolved now and threaded,
                // never sniffed inside the handler.
                let project_root = std::env::current_dir()?;
                let ctx = crate::synaptic_mesh::MeshContext {
                    project_root: project_root.clone(),
                    base_root: crate::synaptic_mesh::conventional_base_root(),
                    node_id: crate::synaptic_mesh::resolve_node_id(),
                };
                let mut svc = crate::synaptic_mesh::MeshService::new(project_root);
                let reply =
                    crate::synaptic_mesh::handle_synaptic_mesh_command(&action, &ctx, &mut svc);
                println!("{}", reply);
                // Hook piggyback contract (spec §Hooks): the hook target
                // ALWAYS exits 0, even when its reply carries a failure —
                // a hook must never block the source push. The generic
                // fallthrough also exits 0, but the invariant is stated
                // (and enforced) explicitly here so a later refactor cannot
                // silently gate a hook on mesh state.
                if matches!(
                    action,
                    crate::synaptic_mesh::SynapticMeshCommands::SyncEnqueue
                ) {
                    return Ok(());
                }
            }
            Commands::Kge {
                action:
                    KgeCommands::Train {
                        namespace,
                        all,
                        epochs,
                        dim,
                        kge_weight,
                    },
            } => {
                if !all && namespace.is_none() {
                    anyhow::bail!("--namespace <ns> or --all is required");
                }
                if all && namespace.is_some() {
                    anyhow::bail!("--namespace and --all are mutually exclusive");
                }
                if !(0.0..=0.3).contains(&kge_weight) {
                    anyhow::bail!("--kge-weight must be in [0, 0.3]");
                }
                // Run TransE KGE training over the namespace graph (spec §5.4).
                crate::kge::cli_train(
                    namespace.as_deref(),
                    all,
                    Some(epochs),
                    Some(dim),
                    Some(kge_weight),
                )?;
            }
            Commands::Shutdown => {
                let config = Config::from_default_path()?;
                let db_path = config.db_path.clone();
                let daemon_addr = resolved_daemon_addr();
                let held = daemon_holds_lock(&db_path);
                // Read now, while the daemon being stopped still holds the
                // lock: a daemon that starts after it rewrites the lock file.
                let mut holder = LockHolder::read(&db_path);
                // A current daemon writes its id before it opens the port, so
                // one that answers without an id was built before the pid file.
                if held && holder == LockHolder::Starting && probe == DaemonProbe::Responsive {
                    holder = LockHolder::Legacy;
                }

                match probe {
                    DaemonProbe::Absent if !held => {
                        println!(
                            "No daemon is running on {}.",
                            daemon_addr.status_description()
                        );
                        return Ok(());
                    }
                    DaemonProbe::Absent => {
                        eprintln!(
                            "A daemon has stopped listening but still holds the database, so it is finishing its final checkpoint. Waiting for it to exit."
                        );
                    }
                    DaemonProbe::Silent => {
                        eprintln!(
                            "Nothing answered on {} within 500ms. Either no daemon is running, or one is busy in the database and cannot answer yet -- those look identical from here. Sending a stop request and waiting; if a daemon is there, this can take a couple of minutes. Do not kill it.",
                            daemon_addr.status_description()
                        );
                    }
                    DaemonProbe::Responsive => {}
                }

                // /shutdown is destructive-class: the operator client, or
                // the daemon refuses the request (DR-5).
                let client = daemon_operator_client();
                // A busy daemon may not answer this either. That is not a
                // failure: the request is queued, so fall through to the wait.
                if probe != DaemonProbe::Absent {
                    match client
                        .post(daemon_addr.url("/shutdown"))
                        .timeout(std::time::Duration::from_secs(10))
                        .send()
                        .await
                    {
                        Ok(res) => {
                            if !res.status().is_success() {
                                let status = res.status();
                                let body = res.text().await.unwrap_or_default();
                                eprintln!("Shutdown refused by daemon (HTTP {}): {}", status, body);
                                std::process::exit(1);
                            }
                        }
                        Err(e) => {
                            if e.is_connect() && !daemon_holds_lock(&db_path) {
                                println!(
                                    "Nothing is listening on {} now -- either a daemon stopped as this ran, or there was never one to stop.",
                                    daemon_addr.status_description()
                                );
                                return Ok(());
                            }
                            eprintln!(
                                "The stop request has not been acknowledged yet: {}. Waiting for the daemon to go anyway.",
                                e
                            );
                        }
                    }
                }

                // Wait for the process, not the port. The listener closes before
                // the final checkpoint runs, so a quiet port proves nothing; the
                // lock is released only once the process has exited. A daemon
                // that was already wedged gets longer, because engine waits of
                // two and a half minutes have been measured.
                let mut saw_lock = held;
                let attempts = if probe == DaemonProbe::Responsive {
                    900
                } else {
                    2400
                };
                for _ in 0..attempts {
                    let held_now = daemon_holds_lock(&db_path);
                    // A client can start a new daemon the moment the old one
                    // lets go, before this loop looks again. A lock held by a
                    // different process id than the one seen at the start means
                    // the daemon being stopped has exited.
                    let current = LockHolder::read(&db_path);
                    let replaced = saw_lock && held_now && holder.replaced_by(current);
                    if held_now && !replaced {
                        if !saw_lock || holder == LockHolder::Starting {
                            // First sight of a holder, or of its process id.
                            holder = current;
                        }
                        saw_lock = true;
                    } else if saw_lock || replaced {
                        let report = stopped_daemon_report(&db_path, holder, current, replaced);
                        if report == FINAL_CHECKPOINT_OK {
                            println!("Daemon stopped and checkpointed.");
                            return Ok(());
                        }
                        if report.is_empty() {
                            eprintln!(
                                "The daemon exited without reporting its final checkpoint, so writes since the last one may not be on disk."
                            );
                        } else {
                            eprintln!(
                                "The daemon exited, but its final checkpoint did not complete: {}",
                                report
                            );
                        }
                        std::process::exit(1);
                    } else if let Err(e) = client
                        .get(daemon_addr.health_url())
                        .timeout(std::time::Duration::from_millis(500))
                        .send()
                        .await
                    {
                        // No lock was ever seen: a daemon built before the lock
                        // existed. Only a refused connection counts as it having
                        // gone, and its checkpoint cannot be confirmed.
                        if e.is_connect() {
                            println!(
                                "Daemon stopped. It predates the shutdown lock, so its final checkpoint cannot be confirmed from here."
                            );
                            return Ok(());
                        }
                    }
                    tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
                }
                eprintln!(
                    "The daemon was still listening after {} seconds. It is probably still finishing a database operation -- leave it, and do not kill it: writes since the last checkpoint would be lost.",
                    attempts / 10
                );
                std::process::exit(1);
            }
            Commands::Bench {
                suite,
                iterations,
                output,
                baseline,
                max_regression_pct,
                fail_on_regression,
                record_metrics,
            } => {
                let cfg = crate::bench::BenchConfig {
                    suite,
                    iterations,
                    output,
                    baseline,
                    max_regression_pct,
                    fail_on_regression,
                    record_metrics,
                };
                let receipt = crate::bench::run_benchmarks(&cfg).await?;
                println!("{}", serde_json::to_string_pretty(&receipt)?);
                if fail_on_regression
                    && let Some(cmp) = &receipt.comparison
                    && !cmp.passed
                {
                    std::process::exit(1);
                }
            }
            Commands::SemanticEval {
                competency,
                retrieval,
                iterations,
                output,
                check,
            } => {
                let outcome =
                    crate::semantic_eval::run_semantic_eval(&competency, &retrieval, iterations)
                        .await;
                let json = serde_json::to_string_pretty(&outcome.receipt)?;
                if let Some(path) = &output {
                    if let Some(parent) = path.parent() {
                        std::fs::create_dir_all(parent)?;
                    }
                    std::fs::write(path, &json)?;
                }
                println!("{json}");
                if check && !outcome.passed {
                    std::process::exit(1);
                }
            }
            Commands::BusMetrics => {
                // Answered from the daemon, never from a bus built here: the
                // pulses are emitted by the daemon that owns the store, so a
                // local bus reports zeros that read as "an idle bus" rather
                // than "there is no bus". `probe` was taken before the
                // database was touched, so this never opens the store.
                let exit = run_bus_metrics(
                    daemon_running,
                    resolved_daemon_addr().addr(),
                    &mut std::io::stdout(),
                    &mut std::io::stderr(),
                )
                .await?;
                if exit != 0 {
                    std::process::exit(exit);
                }
                return Ok(());
            }
            Commands::Status => {
                let config = Config::from_default_path()?;
                let daemon_addr = resolved_daemon_addr();
                let probe = probe_daemon().await;
                let held = daemon_holds_lock(&config.db_path);
                let size = std::fs::metadata(&config.db_path).map(|m| m.len()).ok();
                println!("store: {:?}", config.db_path);
                match size {
                    Some(bytes) => println!("store size: {} bytes", bytes),
                    None => println!("store size: (no file yet)"),
                }
                match probe {
                    DaemonProbe::Responsive => {
                        println!(
                            "daemon: listening on {}, answering",
                            daemon_addr.status_description()
                        );
                        println!("lock: {}", if held { "held" } else { "free" });
                        // Runtime skew (round 3): the answering daemon may be
                        // running an OLDER build than the binary on disk -- the
                        // guinea pig re-verified a shipped fix through a
                        // pre-fix daemon and filed a false "still open".
                        let own = daemon::exe_fingerprint();
                        match skew_verdict(fetch_daemon_info().await.as_ref(), own) {
                            Skew::InSync(v) => {
                                println!(
                                    "build: in sync with this binary ({}, hash {:016x})",
                                    v, own.0
                                );
                                println!("status: healthy -- one daemon is serving every console");
                                std::process::exit(0);
                            }
                            Skew::Stale(detail) => {
                                println!("build: STALE -- {}", detail);
                                println!(
                                    "skew: every tool and schema you see through the daemon belongs to that older build"
                                );
                                println!(
                                    "skew: fix: neurostrata-mcp shutdown, then neurostrata-mcp daemon (restart any session holding an old stdio server)"
                                );
                                println!("status: stale -- answering, but not the build on disk");
                                std::process::exit(3);
                            }
                        }
                    }
                    _ if held => {
                        println!(
                            "daemon: NOT answering at {}, but the store lock is held",
                            daemon_addr.status_description()
                        );
                        println!(
                            "status: busy -- a daemon is still finishing. Do NOT start another; wait, or run neurostrata-mcp shutdown"
                        );
                        std::process::exit(2);
                    }
                    _ => {
                        println!(
                            "daemon: not running at {}",
                            daemon_addr.status_description()
                        );
                        println!("lock: free");
                        println!(
                            "status: down -- safe to start exactly one: neurostrata-mcp daemon"
                        );
                        std::process::exit(1);
                    }
                }
            }
            Commands::Backup { dir, no_open } => {
                // The database is single-writer. When a daemon holds it and
                // `--no-open` was not requested, ask the daemon to do the work
                // rather than fighting it for the lock.
                if daemon_running && !no_open {
                    // /backup is destructive-class: bearer + operator (DR-5).
                    let res = daemon_operator_client()
                        .post(resolved_daemon_addr().url("/backup"))
                        .json(&serde_json::json!({ "dir": dir }))
                        .send()
                        .await?;
                    let status = res.status();
                    let body = res.text().await.unwrap_or_default();
                    if !status.is_success() {
                        eprintln!("Backup failed: {}", body);
                        std::process::exit(1);
                    }
                    println!("{}", body);
                    return Ok(());
                }

                let config = Config::from_default_path()?;
                if !no_open && daemon_busy(probe, daemon_holds_lock(&config.db_path)) {
                    eprintln!("{}", DAEMON_BUSY_MESSAGE);
                    std::process::exit(1);
                }
                if no_open {
                    // #209: an uncoordinated copy is only honest when nobody
                    // else owns the store. While the daemon lock is held the
                    // database, its WAL, and the checkpoint shadow can be
                    // read at different instants, which is exactly the
                    // verify-but-cannot-restore pair this refuses. A
                    // coordinated backup goes through the daemon above.
                    //
                    // #241: the lock is not probed and released — it is held
                    // for the whole copy, so a daemon that starts mid-copy
                    // cannot change the files being copied. The guard is
                    // dropped only after the export returns.
                    let _lock = match hold_store_lock_for_copy(&config.db_path) {
                        Ok(lock) => lock,
                        Err(e) => {
                            eprintln!("{}", e);
                            std::process::exit(1);
                        }
                    };
                    LadybugStore::export_database_files(
                        &config.db_path,
                        std::path::Path::new(&dir),
                    )?;
                    println!("Backed up to {} (no-open file copy)", dir);
                    return Ok(());
                }
                // The width opens the store; exporting never embeds anything.
                // If strict WAL verification refuses to open the store (#196),
                // fall back to a no-open file-copy snapshot so the operator can
                // still capture a verified backup before recovery.
                match LadybugStore::new(
                    config.db_path.to_string_lossy().to_string(),
                    embed::configured_dimensions()?,
                ) {
                    Ok(store) => {
                        let vector_store: Arc<dyn VectorStore> = Arc::new(store);
                        vector_store.export_database(&dir).await?;
                        println!("Backed up to {}", dir);
                    }
                    Err(e) if e.to_string().contains("Refusing to open:") => {
                        eprintln!(
                            "WARN: store open refused by strict WAL verification ({}); falling back to --no-open file-copy backup so the unrecovered store and WAL are captured intact.",
                            e
                        );
                        export_uncoordinated_fallback(&config.db_path, std::path::Path::new(&dir))?;
                        println!("Backed up to {} (no-open file copy)", dir);
                    }
                    Err(e) => return Err(e),
                }
                return Ok(());
            }
            Commands::Restore { dir, into } => {
                // A snapshot is a file copy, so restoring means copying it into
                // place BEFORE any engine opens it -- an open engine maps the
                // file it was created with, and copying under a live handle is
                // exactly the memory-unsafety class the backup bug came from.
                // `restore_snapshot_into` keeps the copy, the target's store
                // lock, and the post-install verification in one locked window.
                let config = Config::from_default_path()?;
                let target = into
                    .map(std::path::PathBuf::from)
                    .unwrap_or_else(|| config.db_path.clone());
                let namespaces = restore_snapshot_into(std::path::Path::new(&dir), &target).await?;
                println!("Restored {} into {:?}", dir, target);
                if !namespaces.is_empty() {
                    println!(
                        "It holds {} namespace(s): {}",
                        namespaces.len(),
                        namespaces.join(", ")
                    );
                }
                if target != config.db_path {
                    println!(
                        "To use it, set db_path in ~/.config/neurostrata/config.json to {:?}",
                        target
                    );
                }
                return Ok(());
            }
            Commands::Task { action } => match action {
                // Read-only, so it never needs the mutating-DB refusal: ask a
                // live daemon, else open the database metadata-only (5.1).
                TaskCommands::Gate {
                    namespace,
                    strict,
                    self_test,
                    rev,
                    git_ref,
                } => {
                    // Q4.3 of docs/design-wiring-panel.md: the gate self-tests
                    // itself against a synthetic in-memory fixture so it can
                    // prove it is still a gate. No daemon, no lock, no DB --
                    // short-circuit BEFORE any probe or lock check.
                    if self_test {
                        let report = crate::task::gate::self_test();
                        let json = report.to_json();
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&json).unwrap_or_default()
                        );
                        if report.passed {
                            println!(
                                "Task gate self-test PASS -- engine produces exactly {:?} ({} violation(s) on {} planted task(s)).",
                                report.expected_kinds, report.total_violations, report.counts.total
                            );
                            return Ok(());
                        } else {
                            eprintln!(
                                "Task gate self-test FAIL.\n  expected: {:?}\n  actual:   {:?}\n  missing:  {:?} (rules the gate silently dropped)\n  extra:    {:?} (rules the gate silently added)",
                                report.expected_kinds,
                                report.actual_kinds,
                                report.missing,
                                report.extra
                            );
                            std::process::exit(1);
                        }
                    }

                    // Both policies print the escape hatch (section 5.1).
                    if skip_gate_value_skips(std::env::var("NEUROSTRATA_SKIP_GATE").ok().as_deref())
                    {
                        eprintln!(
                            "[neurostrata:gate] NEUROSTRATA_SKIP_GATE=1 is set; skipping the gate for '{}'.",
                            namespace
                        );
                        println!(
                            "Task gate: skipped in '{}' (NEUROSTRATA_SKIP_GATE=1).",
                            namespace
                        );
                        return Ok(());
                    }

                    let cwd = std::env::current_dir().unwrap_or_default();
                    let mut scope = crate::task::gate::GateScope::capture(&cwd);
                    let pushed_branch = git_ref
                        .as_deref()
                        .and_then(|r| r.strip_prefix("refs/heads/"))
                        .map(str::to_string);
                    let gate_rev = match rev.as_deref() {
                        None => None,
                        Some(r) => match resolve_commit(&cwd, r) {
                            Some(sha) => Some(crate::doc_gate::GateRev {
                                rev: sha,
                                branch: pushed_branch.clone(),
                            }),
                            None => {
                                eprintln!(
                                    "error: --rev {} does not name a commit here — the gate could NOT run",
                                    r
                                );
                                std::process::exit(2);
                            }
                        },
                    };
                    // The pushed branch, not the checkout's, scopes the
                    // in-progress claim check; the worktree stays the checkout.
                    if pushed_branch.is_some() {
                        scope.branch = pushed_branch;
                    }
                    let outcome: Result<serde_json::Value, String> = if probe
                        == DaemonProbe::Responsive
                    {
                        // Identity before trust (Task 1, J9): verify the
                        // answering process is the expected daemon build
                        // via /info before sending the gate request or
                        // believing its answer -- a squatter on the port
                        // answers /health too, and would harvest the
                        // bearer token the gate request carries.
                        match gate_verify_daemon(
                            fetch_daemon_info().await.as_ref(),
                            daemon::exe_fingerprint(),
                        ) {
                            Err(e) => Err(e),
                            Ok(()) => {
                                request_task_gate(
                                    &daemon_http_client(),
                                    resolved_daemon_addr().addr(),
                                    &namespace,
                                    strict,
                                    &scope,
                                )
                                .await
                            }
                        }
                    } else {
                        match Config::from_default_path() {
                            Err(e) => Err(format!("the config could not be read: {}", e)),
                            Ok(config) => {
                                // Held until the report is read: no daemon starts meanwhile.
                                let store_lock = hold_store_lock(&config.db_path);
                                if store_lock.is_none() {
                                    Err(DAEMON_BUSY_MESSAGE.to_string())
                                } else if probe == DaemonProbe::Silent {
                                    Err(format!(
                                        "nothing answered on {} within 500ms, so a daemon may be busy in the database; not opening it",
                                        resolved_daemon_addr().addr()
                                    ))
                                } else {
                                    let line = crate::task::hook_hygiene_from_cli(&cwd);
                                    if !line.is_empty() {
                                        println!("{}", line);
                                    }
                                    direct_report(&config, &namespace, Some(&scope))
                                        .await
                                        .map(|report| report.gate_json())
                                }
                            }
                        }
                    };

                    // BB-2: a malformed reply must never read as a clean gate.
                    // The verdict is either a violations array, or the report
                    // simply says the verdict is unavailable -- which flows
                    // through the Err arm's strict-aware could-not-check exit.
                    let outcome = outcome.and_then(|body| {
                        body.get("violations")
                            .and_then(|v| v.as_array())
                            .cloned()
                            .ok_or_else(|| {
                                format!(
                                    "the daemon's gate reply was malformed (missing violations array): {}",
                                    body
                                )
                            })
                    });

                    match outcome {
                        Ok(mut violations) => {
                            let doc_root = doc_gate_root(gate_rev.is_some(), &cwd, git_toplevel());
                            // With --rev the pushed commit's own manifest decides,
                            // inside the doc gate; a git failure there refuses.
                            if strict
                                && (gate_rev.is_some()
                                    || doc_root.join("docs").join("manifest.json").is_file())
                            {
                                let doc_report = crate::doc_gate::evaluate_doc_gate_at(
                                    &doc_root,
                                    None,
                                    gate_rev.as_ref(),
                                );
                                if !doc_report.passed {
                                    for v in &doc_report.violations {
                                        violations.push(serde_json::json!({
                                            "kind": format!("doc_gate:{}", v.kind),
                                            "id": v.rule_id,
                                            "detail": format!("{}: {}", v.path, v.detail),
                                        }));
                                    }
                                }
                            }
                            for violation in &violations {
                                println!(
                                    "- [{}] {}: {}",
                                    violation
                                        .get("kind")
                                        .and_then(|k| k.as_str())
                                        .unwrap_or("?"),
                                    violation.get("id").and_then(|i| i.as_str()).unwrap_or("?"),
                                    violation
                                        .get("detail")
                                        .and_then(|d| d.as_str())
                                        .unwrap_or("")
                                );
                            }
                            if !violations.is_empty() {
                                println!();
                            }
                            let ok = violations.is_empty();
                            if ok {
                                println!("Task gate: clean in '{}'.", namespace);
                            } else {
                                println!(
                                    "Task gate: {} violation(s) in '{}'. Fix them (or claim and finish them), then push again.",
                                    violations.len(),
                                    namespace
                                );
                            }
                            std::process::exit(gate_exit_code(Some(ok), strict));
                        }
                        Err(e) => {
                            eprintln!(
                                "[neurostrata:gate] the task gate could not run for '{}': {}",
                                namespace, e
                            );
                            eprintln!(
                                "[neurostrata:gate] {}",
                                if strict {
                                    "--strict: an unavailable database blocks the push."
                                } else {
                                    "continuing anyway: an unavailable database is an ops problem, not agent misconduct. Pass --strict to block."
                                }
                            );
                            std::process::exit(gate_exit_code(None, strict));
                        }
                    }
                }

                // Advisory twin of the gate (section 4): always exits 0.
                TaskCommands::Validate { namespace } => {
                    let fetched = if probe == DaemonProbe::Responsive {
                        match daemon_http_client()
                            .post(resolved_daemon_addr().url("/mcp"))
                            .json(&serde_json::json!({
                                "jsonrpc": "2.0",
                                "id": 1,
                                "method": "tools/call",
                                "params": {
                                    "name": "neurostrata_task_validate",
                                    "arguments": { "namespace": namespace },
                                },
                            }))
                            .timeout(std::time::Duration::from_secs(10))
                            .send()
                            .await
                        {
                            Ok(resp) if resp.status().is_success() => {
                                resp.text().await.ok().and_then(|body| {
                                    serde_json::from_str::<serde_json::Value>(&body)
                                        .ok()
                                        .and_then(|v| {
                                            v.pointer("/result/content/0/text")
                                                .and_then(|t| t.as_str())
                                                .map(String::from)
                                        })
                                })
                            }
                            Ok(resp) => {
                                tracing::debug!(
                                    "daemon /mcp task_validate answered HTTP {}; falling back to the direct report",
                                    resp.status()
                                );
                                None
                            }
                            Err(e) => {
                                tracing::debug!(
                                    "the /mcp task_validate request to the daemon failed: {}; falling back to the direct report",
                                    e
                                );
                                None
                            }
                        }
                    } else {
                        None
                    };

                    match fetched {
                        Some(report) => println!("{}", report),
                        None => match Config::from_default_path() {
                            Err(e) => {
                                eprintln!(
                                    "[neurostrata:gate] the report for '{}' could not be fetched: {}",
                                    namespace, e
                                );
                            }
                            Ok(config) => {
                                // Held until the report is read: no daemon starts meanwhile.
                                let store_lock = hold_store_lock(&config.db_path);
                                if store_lock.is_none() || probe == DaemonProbe::Silent {
                                    eprintln!(
                                        "[neurostrata:gate] the report for '{}' could not be fetched: {}",
                                        namespace, DAEMON_BUSY_MESSAGE
                                    );
                                } else {
                                    match direct_report(&config, &namespace, None).await {
                                        Ok(report) => {
                                            println!(
                                                "{}",
                                                serde_json::to_string_pretty(
                                                    &report.validate_json()
                                                )
                                                .unwrap_or_else(|_| "{}".to_string())
                                            );
                                        }
                                        Err(e) => {
                                            eprintln!(
                                                "[neurostrata:gate] the report for '{}' could not be fetched: {}",
                                                namespace, e
                                            );
                                        }
                                    }
                                }
                            }
                        },
                    }
                    // Always exit 0: the report informs, it never blocks.
                    return Ok(());
                }

                // A store write the daemon can do on our behalf (guinea-pig
                // BUG-5): tearing down the shared daemon for a migration is
                // what pushed an agent toward forcing its own instances. The
                // direct path stays for when no daemon runs at all.
                TaskCommands::Import {
                    namespace,
                    from_beads,
                } => {
                    let summary_json: serde_json::Value = if daemon_running {
                        let res = daemon_http_client()
                            .post(resolved_daemon_addr().url("/tasks/import"))
                            .json(&serde_json::json!({ "namespace": namespace, "from_beads": from_beads }))
                            .send()
                            .await?;
                        let status = res.status();
                        let body = res.text().await.unwrap_or_default();
                        if !status.is_success() {
                            anyhow::bail!(
                                "daemon /mcp task import returned HTTP {}: {}",
                                status,
                                body
                            );
                        }
                        serde_json::from_str(&body).map_err(|e| {
                            anyhow::anyhow!("invalid JSON from daemon /mcp task import: {e}")
                        })?
                    } else {
                        let config = Config::from_default_path()?;
                        // Held for the whole import: no daemon starts meanwhile.
                        let Some(_store_lock) = hold_store_lock(&config.db_path) else {
                            eprintln!("{}", DAEMON_BUSY_MESSAGE);
                            std::process::exit(1);
                        };
                        let embedder = build_embedder()?;
                        let vector_store: Arc<dyn VectorStore> = Arc::new(
                            LadybugStore::new(
                                config.db_path.to_string_lossy().to_string(),
                                embed::configured_dimensions()?,
                            )?
                            .with_serving_descriptor(Some(embedder.embedding_descriptor())),
                        );
                        let res = match crate::task::import_beads(
                            vector_store.clone(),
                            embedder.clone(),
                            &namespace,
                            &from_beads,
                        )
                        .await
                        {
                            Ok(summary) => serde_json::to_value(&summary).unwrap_or_default(),
                            Err(e) => {
                                eprintln!("{}", e);
                                std::process::exit(1);
                            }
                        };
                        if vector_store.is_dirty()
                            && let Err(e) = vector_store.checkpoint().await
                        {
                            tracing::warn!("task import checkpoint failed: {e}");
                        }
                        res
                    };
                    let get = |k: &str| summary_json.get(k).and_then(|v| v.as_u64()).unwrap_or(0);
                    println!(
                        "Imported {} new task(s) into '{}'; skipped {} already imported; {} non-issue line(s), {} malformed line(s); {} secret(s) redacted.",
                        get("created"),
                        namespace,
                        get("skipped_existing"),
                        get("non_issue_lines"),
                        get("malformed_lines"),
                        get("redactions")
                    );
                    if get("created") > 0 {
                        println!(
                            "Check the migration with: neurostrata-mcp task validate '{}'",
                            namespace
                        );
                    }
                    return Ok(());
                }
            },
            Commands::Setup { repo_path } => {
                let repo = match repo_path {
                    Some(p) => p,
                    None => {
                        std::env::current_dir().with_context(|| "cannot determine current_dir")?
                    }
                };
                match setup::run_setup(&repo) {
                    Ok(report) => {
                        if report.verified {
                            println!("Setup complete. Daemon healthy.");
                            println!("Backup timer installed: {}", report.backup_installed);
                        } else if report.daemon_installed {
                            println!(
                                "Setup complete. Daemon installed but did not become healthy — see notes above."
                            );
                        } else {
                            println!("Setup complete (manual steps required for this platform).");
                        }
                        return Ok(());
                    }
                    Err(e) => {
                        eprintln!("setup failed: {}", e);
                        std::process::exit(1);
                    }
                }
            }
            Commands::DocGate { root, json } => {
                let target_root = root
                    .or_else(git_toplevel)
                    .or_else(|| std::env::current_dir().ok())
                    .unwrap_or_else(|| std::path::PathBuf::from("."));
                let report = crate::doc_gate::evaluate_doc_gate(&target_root, None);
                if json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&report)
                            .context("failed to serialize CLI JSON output")?
                    );
                } else if report.passed {
                    println!(
                        "PASS doc-gate (connector={}, tiers={}, rules={})",
                        report.connector_id, report.checked_tiers, report.checked_rules
                    );
                } else {
                    eprintln!(
                        "FAIL doc-gate (connector={}, violations={}):",
                        report.connector_id,
                        report.violations.len()
                    );
                    for v in &report.violations {
                        eprintln!("  - [{} / {}] {}: {}", v.rule_id, v.kind, v.path, v.detail);
                    }
                }
                if !report.passed {
                    std::process::exit(1);
                }
                return Ok(());
            }
            Commands::Workflow { action } => {
                match action {
                    WorkflowCommands::Status { root, json: _ } => {
                        let target_root = root
                            .or_else(git_toplevel)
                            .or_else(|| std::env::current_dir().ok())
                            .unwrap_or_else(|| std::path::PathBuf::from("."));
                        let connector = crate::workflow::resolve_workflow_connector(&target_root);
                        let scope = connector.capture_scope(&target_root);
                        let (revision_id, dirty_state_hash) =
                            connector.capture_state_digest(&target_root);
                        let changed_paths = connector.changed_paths(&target_root);
                        let payload = serde_json::json!({
                            "connector_id": connector.connector_id(),
                            "scope": scope,
                            "state_digest": {
                                "revision_id": revision_id,
                                "dirty_state_hash": dirty_state_hash,
                            },
                            "changed_paths": changed_paths,
                        });
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&payload)
                                .context("failed to serialize CLI JSON output")?
                        );
                    }
                    WorkflowCommands::Transitions { json: _ } => {
                        let sample = crate::workflow::evaluate_workflow_transition(
                            crate::workflow::WorkflowStage::Unpreflighted,
                            crate::workflow::WorkflowEvent::LoadContext,
                        );
                        let payload = serde_json::json!({
                            "initial_stage": sample.from,
                            "after_load_context": sample.to,
                            "edges": crate::workflow::WORKFLOW_TABLE,
                        });
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&payload)
                                .context("failed to serialize CLI JSON output")?
                        );
                    }
                    WorkflowCommands::Install { root, json: _ } => {
                        let target_root = root
                            .or_else(git_toplevel)
                            .or_else(|| std::env::current_dir().ok())
                            .unwrap_or_else(|| std::path::PathBuf::from("."));
                        let connector = crate::workflow::resolve_workflow_connector(&target_root);
                        match connector.install_triggers(&target_root) {
                            Ok(report) => {
                                println!(
                                    "{}",
                                    serde_json::to_string_pretty(&report).unwrap_or_default()
                                );
                            }
                            Err(e) => {
                                eprintln!("ERROR: {e}");
                                std::process::exit(1);
                            }
                        }
                    }
                }
                return Ok(());
            }
            Commands::DataConnector { .. } => { /* handled after store open */ }
            Commands::Hooks { action } => match action {
                HooksCommands::Install { force, namespace } => {
                    let root = match git_toplevel().or_else(|| std::env::current_dir().ok()) {
                        Some(r) => r,
                        None => {
                            eprintln!(
                                "ERROR: cannot determine git repository root or current working directory."
                            );
                            std::process::exit(1);
                        }
                    };
                    if !root.join(".git").exists() {
                        eprintln!(
                            "ERROR: {:?} is not a git repository; there is nowhere to install the pre-push hook.",
                            root
                        );
                        std::process::exit(1);
                    }
                    let caller_dir = std::env::current_dir().unwrap_or_else(|_| root.clone());
                    let caller_dir = dunce::canonicalize(&caller_dir).unwrap_or(caller_dir);
                    let report = run_hooks_install(
                        &root,
                        &caller_dir,
                        force,
                        namespace.as_deref(),
                        || async { open_cli_root_registry(probe_daemon().await).await },
                    )
                    .await;
                    for line in &report.out {
                        println!("{line}");
                    }
                    for line in &report.err {
                        eprintln!("{line}");
                    }
                    if report.code != 0 {
                        std::process::exit(report.code);
                    }
                    return Ok(());
                }
                HooksCommands::InstallPreCommit => {
                    let root = match git_toplevel().or_else(|| std::env::current_dir().ok()) {
                        Some(r) => r,
                        None => {
                            eprintln!(
                                "ERROR: cannot determine git repository root or current working directory."
                            );
                            std::process::exit(1);
                        }
                    };
                    if !root.join(".git").exists() {
                        eprintln!(
                            "ERROR: {:?} is not a git repository; there is nowhere to install the pre-commit hook.",
                            root
                        );
                        std::process::exit(1);
                    }
                    match install_pre_commit_hook(&root) {
                        Ok(target) => {
                            println!(
                                "Installed the NeuroStrata pre-commit graph ledger at {}.",
                                target.display()
                            );
                            return Ok(());
                        }
                        Err(e) => {
                            eprintln!("{}", e);
                            std::process::exit(1);
                        }
                    }
                }
            },
            other => {
                let graph_target = if let Commands::ExportGraph {
                    out_path,
                    source_id,
                    ..
                } = &other
                {
                    let source_config = source_id
                        .as_ref()
                        .map(|_| Config::from_default_path())
                        .transpose()?;
                    let empty_contexts = std::collections::HashMap::new();
                    let contexts = source_config
                        .as_ref()
                        .map(|config| &config.project_contexts)
                        .unwrap_or(&empty_contexts);
                    let project_root =
                        std::env::var_os("NEUROSTRATA_PROJECT_ROOT").map(std::path::PathBuf::from);
                    let invocation_dir = std::env::current_dir()?;
                    Some(crate::source_context::resolve_graph_output_path(
                        out_path.as_deref().map(std::path::Path::new),
                        source_id.as_deref(),
                        contexts,
                        project_root.as_deref(),
                        &invocation_dir,
                    )?)
                } else {
                    None
                };

                // AW-C4: `--dry-run` is read-only — it never opens the store —
                // so it runs even while the daemon holds the lock.
                if let Commands::Ingest {
                    dry_run: true,
                    dir,
                    namespace,
                    schema_path,
                    dry_run_mode,
                } = &other
                {
                    return run_ingest_dry_run(
                        namespace,
                        dir,
                        schema_path.as_deref(),
                        dry_run_mode,
                    )
                    .await;
                }

                // `storage status` and `storage verify-snapshot` are path-only
                // filesystem inspections (spec 2026-10-28-tdb2-storage-hygiene-design.md)
                // and must run without opening `LadybugStore` so they remain
                // available when strict WAL verification refuses an open or
                // when a daemon holds the lock (#196).
                if let Commands::Storage { action } = other {
                    match action {
                        StorageCommands::Status => {
                            let out = crate::server::handle_storage_status_from_config();
                            println!("{}", out);
                        }
                        StorageCommands::VerifySnapshot { dir } => {
                            match crate::storage::verify_snapshot(std::path::Path::new(&dir)) {
                                Ok(report) if report.valid => {
                                    println!("Verified snapshot in {}: valid", dir);
                                }
                                Ok(report) if report.integrity_ok => {
                                    // #209: the bytes match their checksums,
                                    // but the snapshot was taken without the
                                    // store lock. That is restorable and it is
                                    // not a full `valid` verdict.
                                    println!(
                                        "Verified snapshot in {}: integrity ok, uncoordinated ({}) -- the bytes match their checksums, but the database, WAL, and checkpoint state were captured without the store lock, so this is not a coordinated snapshot",
                                        dir, report.provenance
                                    );
                                }
                                Ok(report) => {
                                    eprintln!("Snapshot verification failed: {:?}", report.error);
                                    std::process::exit(1);
                                }
                                Err(e) => {
                                    eprintln!("Snapshot verification failed: {}", e);
                                    std::process::exit(1);
                                }
                            }
                        }
                    }
                    return Ok(());
                }

                if daemon_running {
                    // Read-only graph export is not a store mutation: it rides
                    // the daemon like backup does, instead of demanding a
                    // shutdown (the same trap as guinea-pig BUG-5).
                    if let Commands::ExportGraph {
                        exclude_superseded,
                        include_archived,
                        clear,
                        source_id: cli_source_id,
                        ..
                    } = &other
                    {
                        let target_path = graph_target
                            .as_ref()
                            .expect("export graph target resolved before daemon dispatch");
                        let anchor_root = std::env::var_os("NEUROSTRATA_ANCHOR_ROOT")
                            .map(std::path::PathBuf::from);
                        // AW-A2: `--source-id <id>` on the CLI scopes the
                        // export just like the env var it falls back to.
                        let source_id = cli_source_id
                            .clone()
                            .or_else(|| std::env::var("NEUROSTRATA_SOURCE_ID").ok());
                        let anchor_override = crate::source_context::scoped_anchor_override(
                            anchor_root.as_deref(),
                            source_id.as_deref(),
                        );
                        let mut url = reqwest::Url::parse(&resolved_daemon_addr().url("/graph"))?;
                        {
                            let mut query = url.query_pairs_mut();
                            query
                                .append_pair(
                                    "include_superseded",
                                    &(!exclude_superseded).to_string(),
                                )
                                .append_pair("include_archived", &include_archived.to_string())
                                .append_pair("all", "true")
                                .append_pair("clear", &clear.to_string());
                            if let Some(anchor) = anchor_override.as_ref() {
                                query
                                    .append_pair(
                                        "anchor_root",
                                        &anchor.project_root.to_string_lossy(),
                                    )
                                    .append_pair("source_id", &anchor.source_id);
                            }
                        }
                        let res = daemon_http_client().get(url).send().await?;
                        let status = res.status();
                        let body = res.text().await.unwrap_or_default();
                        if !status.is_success() {
                            eprintln!("Graph export failed: {}", body);
                            std::process::exit(1);
                        }
                        println!("Exporting Memory Graph to {}", target_path.display());
                        if let Some(parent) = target_path
                            .parent()
                            .filter(|parent| !parent.as_os_str().is_empty())
                        {
                            std::fs::create_dir_all(parent)?;
                        }
                        std::fs::write(target_path, body)?;
                        println!("Graph exported successfully.");
                        return Ok(());
                    }
                    // Read-only tools run against the daemon's store without
                    // opening an engine here (guinea-pig BUG-8): doctor --help
                    // says "changing nothing", and the recovery moment is
                    // exactly when the daemon is up and least safe to stop.
                    let read = ReadSource::Daemon;
                    let daemon_addr = resolved_daemon_addr();
                    match &other {
                        Commands::Doctor { namespace } => {
                            run_doctor(&read, namespace.as_deref()).await?;
                            return Ok(());
                        }
                        Commands::Namespaces => {
                            run_namespaces(&read).await?;
                            return Ok(());
                        }
                        Commands::List { namespace } => {
                            run_list(&read, namespace).await?;
                            return Ok(());
                        }
                        Commands::Delete { namespace, id } => {
                            let res = daemon_operator_client()
                                .post(daemon_addr.url("/delete"))
                                .json(&serde_json::json!({ "namespace": namespace, "id": id }))
                                .send()
                                .await
                                .map_err(|e| anyhow::anyhow!("delete request failed: {e}"))?;
                            let status = res.status();
                            let body = res.text().await.unwrap_or_default();
                            if status.is_success() {
                                println!("Memory deleted successfully.");
                                return Ok(());
                            }
                            eprintln!("Delete failed: {}", body);
                            std::process::exit(1);
                        }
                        Commands::Archive { namespace, id } => {
                            let res = daemon_http_client()
                                .post(daemon_addr.url("/memory/archive"))
                                .json(&serde_json::json!({ "namespace": namespace, "id": id }))
                                .send()
                                .await
                                .map_err(|e| anyhow::anyhow!("archive request failed: {e}"))?;
                            let status = res.status();
                            let body = res.text().await.unwrap_or_default();
                            if status.is_success() {
                                println!("{}", body);
                                return Ok(());
                            }
                            eprintln!("{}", body);
                            std::process::exit(1);
                        }
                        Commands::Edit {
                            namespace,
                            id,
                            new_namespace,
                            content,
                            location,
                        } => {
                            let res = daemon_http_client()
                                .post(daemon_addr.url("/edit"))
                                .json(&serde_json::json!({
                                    "old_namespace": namespace,
                                    "id": id,
                                    "new_namespace": new_namespace,
                                    "content": content,
                                    "location": location,
                                }))
                                .send()
                                .await
                                .map_err(|e| anyhow::anyhow!("edit request failed: {e}"))?;
                            let status = res.status();
                            let body = res.text().await.unwrap_or_default();
                            if status.is_success() {
                                println!("Successfully edited memory {}", id);
                                return Ok(());
                            }
                            if status == reqwest::StatusCode::NOT_FOUND {
                                eprintln!("No memory with id {} in namespace {}.", id, namespace);
                                std::process::exit(1);
                            }
                            if status == reqwest::StatusCode::CONFLICT {
                                eprintln!(
                                    "{} was written by directory ingestion, so the next ingest would overwrite an edit. Change the file and ingest again instead.",
                                    id
                                );
                                std::process::exit(1);
                            }
                            eprintln!("Edit failed: {}", body);
                            std::process::exit(1);
                        }
                        Commands::SetMetadata {
                            namespace,
                            id,
                            metadata,
                        } => {
                            let new_metadata: serde_json::Value = serde_json::from_str(metadata)
                                .map_err(|e| anyhow::anyhow!("Invalid JSON metadata: {}", e))?;
                            let res = daemon_http_client()
                                .post(daemon_addr.url("/set-metadata"))
                                .json(&serde_json::json!({
                                    "namespace": namespace,
                                    "id": id,
                                    "metadata": new_metadata,
                                }))
                                .send()
                                .await
                                .map_err(|e| anyhow::anyhow!("set-metadata request failed: {e}"))?;
                            let status = res.status();
                            let body = res.text().await.unwrap_or_default();
                            if status.is_success() {
                                println!("Successfully updated metadata for memory {}", id);
                                return Ok(());
                            }
                            if status == reqwest::StatusCode::NOT_FOUND {
                                eprintln!("No memory with id {} in namespace {}.", id, namespace);
                                std::process::exit(1);
                            }
                            if status == reqwest::StatusCode::CONFLICT {
                                eprintln!(
                                    "{} was written by directory ingestion and cannot be updated.",
                                    id
                                );
                                std::process::exit(1);
                            }
                            eprintln!("Set-metadata failed: {}", body);
                            std::process::exit(1);
                        }
                        Commands::Action { action } => {
                            let req_body = action_command_to_json(action)?;
                            let res = daemon_http_client()
                                .post(daemon_addr.url("/action"))
                                .json(&req_body)
                                .send()
                                .await
                                .map_err(|e| anyhow::anyhow!("action request failed: {e}"))?;
                            let body = res.text().await.unwrap_or_default();
                            println!("{}", body);
                            let parsed: serde_json::Value =
                                serde_json::from_str(&body).unwrap_or_default();
                            if parsed.get("ok").and_then(|v| v.as_bool()) == Some(true) {
                                return Ok(());
                            }
                            std::process::exit(1);
                        }
                        Commands::Scenario { scenario } => {
                            let req_body = scenario_command_to_json(scenario)?;
                            let res = daemon_http_client()
                                .post(daemon_addr.url("/scenario"))
                                .json(&req_body)
                                .send()
                                .await
                                .map_err(|e| anyhow::anyhow!("scenario request failed: {e}"))?;
                            let body = res.text().await.unwrap_or_default();
                            println!("{}", body);
                            let parsed: serde_json::Value =
                                serde_json::from_str(&body).unwrap_or_default();
                            if parsed.get("ok").and_then(|v| v.as_bool()) == Some(true) {
                                return Ok(());
                            }
                            std::process::exit(1);
                        }
                        Commands::ObjectView {
                            namespace,
                            id,
                            scenario_id,
                            include_history_limit,
                            evaluate_action_preconditions,
                            max_bytes,
                            principal,
                        } => {
                            let mut req_body = serde_json::json!({
                                "namespace": namespace,
                                "id": id,
                                "include_history_limit": include_history_limit,
                                "evaluate_action_preconditions": evaluate_action_preconditions,
                                "max_bytes": max_bytes,
                            });
                            if let Some(s) = scenario_id {
                                req_body["scenario_id"] = serde_json::json!(s);
                            }
                            if let Some(p) = principal {
                                req_body["principal"] = serde_json::json!(p);
                            }
                            let res = daemon_http_client()
                                .post(daemon_addr.url("/object-view"))
                                .json(&req_body)
                                .send()
                                .await
                                .map_err(|e| anyhow::anyhow!("object-view request failed: {e}"))?;
                            let body = res.text().await.unwrap_or_default();
                            println!("{}", body);
                            let parsed: serde_json::Value =
                                serde_json::from_str(&body).unwrap_or_default();
                            if parsed.get("ok").and_then(|v| v.as_bool()) == Some(true) {
                                return Ok(());
                            }
                            std::process::exit(1);
                        }
                        Commands::Locate {
                            namespace,
                            query,
                            path_prefix,
                            symbols_only,
                            max_locations,
                            max_bytes,
                            project_root,
                            principal,
                        } => {
                            let mut req_body = serde_json::json!({
                                "namespace": namespace,
                                "query": query,
                                "symbols_only": symbols_only,
                                "max_locations": max_locations,
                                "max_bytes": max_bytes,
                            });
                            if let Some(p) = path_prefix {
                                req_body["path_prefix"] = serde_json::json!(p);
                            }
                            if let Some(r) = project_root {
                                req_body["project_root"] = serde_json::json!(r);
                            }
                            if let Some(p) = principal {
                                req_body["principal"] = serde_json::json!(p);
                            }
                            let res = daemon_http_client()
                                .post(daemon_addr.url("/locate"))
                                .json(&req_body)
                                .send()
                                .await
                                .map_err(|e| anyhow::anyhow!("locate request failed: {e}"))?;
                            let body = res.text().await.unwrap_or_default();
                            println!("{}", body);
                            let parsed: serde_json::Value =
                                serde_json::from_str(&body).unwrap_or_default();
                            if parsed.get("ok").and_then(|v| v.as_bool()) == Some(true) {
                                return Ok(());
                            }
                            std::process::exit(1);
                        }
                        Commands::DiffTour {
                            namespace,
                            diff_file,
                            diff_text,
                            project_root,
                            max_blast_radius_callers,
                            principal,
                        } => {
                            let resolved_diff = if let Some(t) = diff_text {
                                Some(t.clone())
                            } else if let Some(f) = diff_file {
                                if f == "-" {
                                    use std::io::Read;
                                    let mut buf = String::new();
                                    let _ = std::io::stdin().read_to_string(&mut buf);
                                    Some(buf)
                                } else {
                                    std::fs::read_to_string(f).ok()
                                }
                            } else {
                                None
                            };
                            let mut req_body = serde_json::json!({
                                "namespace": namespace,
                                "max_blast_radius_callers": max_blast_radius_callers,
                            });
                            if let Some(d) = resolved_diff {
                                req_body["diff_text"] = serde_json::json!(d);
                            }
                            if let Some(r) = project_root {
                                req_body["project_root"] = serde_json::json!(r);
                            }
                            if let Some(p) = principal {
                                req_body["principal"] = serde_json::json!(p);
                            }
                            let res = daemon_http_client()
                                .post(daemon_addr.url("/diff-tour"))
                                .json(&req_body)
                                .send()
                                .await
                                .map_err(|e| anyhow::anyhow!("diff-tour request failed: {e}"))?;
                            let body = res.text().await.unwrap_or_default();
                            println!("{}", body);
                            let parsed: serde_json::Value =
                                serde_json::from_str(&body).unwrap_or_default();
                            if parsed.get("ok").and_then(|v| v.as_bool()) == Some(true) {
                                return Ok(());
                            }
                            std::process::exit(1);
                        }
                        Commands::Insights {
                            namespace,
                            action,
                            name,
                            title,
                            query_kind,
                            query,
                            path_prefix,
                            from_ts,
                            to_ts,
                            backfill_points,
                            principal,
                        } => {
                            let mut req_body = serde_json::json!({
                                "namespace": namespace,
                                "action": action,
                            });
                            if let Some(v) = name {
                                req_body["name"] = serde_json::json!(v);
                            }
                            if let Some(v) = title {
                                req_body["title"] = serde_json::json!(v);
                            }
                            if let Some(v) = query_kind {
                                req_body["query_kind"] = serde_json::json!(v);
                            }
                            if let Some(v) = query {
                                req_body["query"] = serde_json::json!(v);
                            }
                            if let Some(v) = path_prefix {
                                req_body["path_prefix"] = serde_json::json!(v);
                            }
                            if let Some(v) = from_ts {
                                req_body["from_ts"] = serde_json::json!(v);
                            }
                            if let Some(v) = to_ts {
                                req_body["to_ts"] = serde_json::json!(v);
                            }
                            if let Some(v) = backfill_points {
                                req_body["backfill_points"] = serde_json::json!(v);
                            }
                            if let Some(v) = principal {
                                req_body["principal"] = serde_json::json!(v);
                            }
                            let res = daemon_http_client()
                                .post(daemon_addr.url("/insights"))
                                .json(&req_body)
                                .send()
                                .await
                                .map_err(|e| anyhow::anyhow!("insights request failed: {e}"))?;
                            let body = res.text().await.unwrap_or_default();
                            println!("{}", body);
                            let parsed: serde_json::Value =
                                serde_json::from_str(&body).unwrap_or_default();
                            if parsed.get("ok").and_then(|v| v.as_bool()) == Some(true) {
                                return Ok(());
                            }
                            std::process::exit(1);
                        }
                        Commands::Taxonomy { taxonomy } => {
                            let req_body = taxonomy_command_to_json(taxonomy)?;
                            let res = daemon_http_client()
                                .post(daemon_addr.url("/taxonomy"))
                                .json(&req_body)
                                .send()
                                .await
                                .map_err(|e| anyhow::anyhow!("taxonomy request failed: {e}"))?;
                            let body = res.text().await.unwrap_or_default();
                            println!("{}", body);
                            let parsed: serde_json::Value =
                                serde_json::from_str(&body).unwrap_or_default();
                            if parsed.get("ok").and_then(|v| v.as_bool()) == Some(true) {
                                return Ok(());
                            }
                            std::process::exit(1);
                        }
                        Commands::OntologyCatalog { catalog } => {
                            let req_body = ontology_catalog_command_to_json(catalog);
                            let res = daemon_http_client()
                                .post(daemon_addr.url("/ontology-catalog"))
                                .json(&req_body)
                                .send()
                                .await
                                .map_err(|e| {
                                    anyhow::anyhow!("ontology-catalog request failed: {e}")
                                })?;
                            let body = res.text().await.unwrap_or_default();
                            println!("{}", body);
                            let parsed: serde_json::Value =
                                serde_json::from_str(&body).unwrap_or_default();
                            if parsed.get("ok").and_then(|v| v.as_bool()) == Some(true) {
                                return Ok(());
                            }
                            std::process::exit(1);
                        }
                        _ => {}
                    }
                    eprintln!(
                        "CRITICAL ERROR: The NeuroStrata daemon is currently running (likely via OpenCode) and holds the database lock."
                    );
                    eprintln!(
                        "You cannot run database-modifying CLI commands while the daemon is active."
                    );
                    eprintln!(
                        "Run `neurostrata-mcp shutdown` to stop it safely -- killing the process discards any writes made since the last checkpoint."
                    );
                    std::process::exit(1);
                }

                let config = Config::from_default_path()?;
                // Held for the whole command: no daemon starts meanwhile.
                let Some(_store_lock) = hold_store_lock(&config.db_path) else {
                    eprintln!("{}", DAEMON_BUSY_MESSAGE);
                    std::process::exit(1);
                };
                // #390: a read-only fallback command on a fresh path has
                // nothing to read. Constructing the store here would create
                // `ladybug.db` with no store-state sidecar; the next
                // interactive command reads that bare file as "has data"
                // and voids the pending setup-time model choice. Doctor is
                // the one read arm with its own no-open diagnostics.
                if answers_without_opening_store(&config.db_path, &other) {
                    if matches!(&other, Commands::Doctor { .. }) {
                        let status = crate::storage::compute_storage_status(
                            &config.db_path,
                            &config.storage_hygiene,
                        );
                        eprintln!(
                            "Doctor: no store at {:?} yet. Storage diagnostics (no-open): store_bytes={}, wal_bytes={}, wal_age_secs={:?}, wal_recovery_artifact_count={}, wal_recovery_artifact_bytes={}",
                            config.db_path,
                            status.store_bytes,
                            status.wal_bytes,
                            status.wal_age_secs,
                            status.wal_recovery_artifact_count,
                            status.wal_recovery_artifact_bytes,
                        );
                    } else {
                        eprintln!(
                            "No store at {:?} yet; nothing to read. Run setup before querying.",
                            config.db_path
                        );
                    }
                    return Ok(());
                }
                // Refuse a reserved ingest destination before the store is
                // opened. On a fresh configured path the open itself creates
                // the database, so a command that must be rejected would
                // otherwise leave a store behind for the operator to clean up.
                match &other {
                    Commands::IngestScip { namespace, .. } | Commands::Ingest { namespace, .. } => {
                        reject_reserved_ingest_destination(namespace)?;
                    }
                    _ => {}
                }
                let concrete_store: Arc<LadybugStore> = match LadybugStore::new(
                    config.db_path.to_string_lossy().to_string(),
                    embed::configured_dimensions()?,
                ) {
                    Ok(store) => Arc::new(store),
                    Err(e) => {
                        if matches!(other, Commands::Doctor { .. }) {
                            let status = crate::storage::compute_storage_status(
                                &config.db_path,
                                &config.storage_hygiene,
                            );
                            eprintln!(
                                "Doctor: store at {:?} could not be opened: {}",
                                config.db_path, e
                            );
                            eprintln!(
                                "Storage diagnostics (no-open): store_bytes={}, wal_bytes={}, wal_age_secs={:?}, wal_recovery_artifact_count={}, wal_recovery_artifact_bytes={}",
                                status.store_bytes,
                                status.wal_bytes,
                                status.wal_age_secs,
                                status.wal_recovery_artifact_count,
                                status.wal_recovery_artifact_bytes,
                            );
                        }
                        return Err(e);
                    }
                };
                let vector_store: Arc<dyn VectorStore> = concrete_store.clone();

                if let Commands::DataConnector { action } = &other {
                    let workspace_root =
                        std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
                    let (namespace, args_json, principal) = match action {
                        DataConnectorCommands::List => (
                            "NeuroStrata".to_string(),
                            serde_json::json!({ "operation": "list_connectors" }),
                            None,
                        ),
                        DataConnectorCommands::Describe {
                            connector_id,
                            pool_id,
                            principal,
                        } => (
                            "NeuroStrata".to_string(),
                            serde_json::json!({
                                "operation": "describe_pool",
                                "connector_id": connector_id,
                                "pool_id": pool_id,
                            }),
                            principal.clone(),
                        ),
                        DataConnectorCommands::RegisterPointer {
                            namespace,
                            payload,
                            connector_id,
                            pointer_id,
                            pool_id,
                            pointer_uri,
                            entity_type,
                            captured_at_secs,
                            max_staleness_secs,
                            principal,
                        } => {
                            let payload_value: serde_json::Value = match payload {
                                Some(raw) => {
                                    let text = if let Some(file_path) = raw.strip_prefix('@') {
                                        std::fs::read_to_string(file_path).map_err(|e| {
                                            anyhow::anyhow!(
                                                "read payload file {}: {}",
                                                file_path,
                                                e
                                            )
                                        })?
                                    } else {
                                        raw.clone()
                                    };
                                    serde_json::from_str(&text)
                                        .context("data-connector register-pointer payload must be valid JSON")?
                                }
                                None => serde_json::json!({}),
                            };
                            let pointer_id_value = pointer_id
                                .clone()
                                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
                            let record = serde_json::json!({
                                "pointer_id": pointer_id_value,
                                "connector_id": connector_id.clone().unwrap_or_else(|| "memory_pool".to_string()),
                                "pool_id": pool_id.clone().unwrap_or_else(|| "default".to_string()),
                                "pointer_uri": pointer_uri.clone().unwrap_or_else(|| "records".to_string()),
                                "entity_type": entity_type.clone().unwrap_or_else(|| "json_record".to_string()),
                                "expected_source_sha256": payload_value.get("expected_source_sha256").cloned().unwrap_or(serde_json::Value::Null),
                                "captured_at_secs": captured_at_secs.unwrap_or_else(|| std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs()),
                                "max_staleness_secs": max_staleness_secs.unwrap_or(0),
                            });
                            (
                                namespace.clone(),
                                serde_json::json!({ "operation": "register_pointer", "record": record }),
                                principal.clone(),
                            )
                        }
                        DataConnectorCommands::Resolve {
                            namespace,
                            pointer_id,
                            offset,
                            limit,
                            max_bytes,
                            now_secs,
                            principal,
                        } => (
                            namespace.clone(),
                            serde_json::json!({
                                "operation": "resolve_pointer",
                                "req": {
                                    "pointer_id": pointer_id,
                                    "offset": offset,
                                    "limit": limit,
                                    "max_bytes": max_bytes,
                                },
                                "now_secs": now_secs.unwrap_or_else(|| std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs()),
                            }),
                            principal.clone(),
                        ),
                        DataConnectorCommands::ApplyEffect {
                            namespace,
                            pointer_id,
                            operation,
                            payload,
                            action_receipt_id,
                            idempotency_key,
                            expected_source_sha256,
                            now_secs,
                            principal,
                        } => {
                            let payload_value: serde_json::Value = match payload {
                                Some(raw) => {
                                    let text = if let Some(file_path) = raw.strip_prefix('@') {
                                        std::fs::read_to_string(file_path).map_err(|e| {
                                            anyhow::anyhow!(
                                                "read payload file {}: {}",
                                                file_path,
                                                e
                                            )
                                        })?
                                    } else {
                                        raw.clone()
                                    };
                                    serde_json::from_str(&text).context(
                                        "data-connector apply-effect payload must be valid JSON",
                                    )?
                                }
                                None => serde_json::json!({}),
                            };
                            (
                                namespace.clone(),
                                serde_json::json!({
                                    "operation": "apply_effect",
                                    "req": {
                                        "pointer_id": pointer_id,
                                        "operation": operation,
                                        "payload": payload_value,
                                        "action_receipt_id": action_receipt_id,
                                        "expected_source_sha256": expected_source_sha256,
                                        "idempotency_key": idempotency_key,
                                    },
                                    "now_secs": now_secs.unwrap_or_else(|| std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs()),
                                }),
                                principal.clone(),
                            )
                        }
                        DataConnectorCommands::Mediate {
                            namespace,
                            from_stage,
                            to_stage,
                            gate_passed,
                            pointer_id,
                            offset,
                            limit,
                            max_bytes,
                            now_secs,
                            principal,
                        } => (
                            namespace.clone(),
                            serde_json::json!({
                                "operation": "mediate",
                                "from_stage": from_stage,
                                "to_stage": to_stage,
                                "gate_passed": gate_passed,
                                "slice_req": {
                                    "pointer_id": pointer_id,
                                    "offset": offset,
                                    "limit": limit,
                                    "max_bytes": max_bytes,
                                },
                                "now_secs": now_secs.unwrap_or_else(|| std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs()),
                            }),
                            principal.clone(),
                        ),
                    };
                    if let Err(error) = crate::server::enforce_external_connector_principal(
                        args_json
                            .get("operation")
                            .and_then(|v| v.as_str())
                            .unwrap_or_default(),
                        principal.as_deref(),
                    ) {
                        eprintln!("data-connector error: {}", error);
                        std::process::exit(1);
                    }
                    let bus = Arc::new(crate::events::ThalamicBus::new(daemon::BUS_CAPACITY));
                    let kernel = crate::kernel::AgentKernel::new(
                        concrete_store.clone(),
                        bus,
                        workspace_root,
                    );
                    match kernel
                        .execute_connector_command(&namespace, &args_json, principal.as_deref())
                        .await
                    {
                        Ok(value) => {
                            println!(
                                "{}",
                                serde_json::to_string_pretty(&value).unwrap_or_default()
                            );
                        }
                        Err(e) => {
                            eprintln!("data-connector error: {}", e);
                            std::process::exit(1);
                        }
                    }
                    return Ok(());
                }

                let read = ReadSource::Direct(vector_store.clone());

                // CLI fallback: hook hygiene against the CWD git root (daemon down).
                let cwd = std::env::current_dir().unwrap_or_default();
                let line = crate::task::hook_hygiene_from_cli(&cwd);
                if !line.is_empty() {
                    println!("{}", line);
                }

                match other {
                    Commands::Storage { .. } => unreachable!("handled before store open"),
                    Commands::Chat { action } => match action {
                        ChatCommands::Ask {
                            namespace,
                            question,
                            top_k,
                        } => {
                            let embedder = build_embedder()?;
                            bind_fallback_serving_descriptor(&vector_store, &embedder);
                            let args = serde_json::json!({
                                "namespace": namespace,
                                "question": question,
                                "top_k": top_k,
                            });
                            let out = crate::server::handle_chat_ask_cli(
                                &args,
                                embedder.clone(),
                                vector_store.clone(),
                            )
                            .await;
                            println!("{}", out);
                        }
                    },
                    Commands::Metrics { action } => match action {
                        MetricsCommands::List { namespace } => {
                            let args = serde_json::json!({ "namespace": namespace });
                            let out =
                                crate::server::handle_metrics_list(&args, vector_store.clone())
                                    .await;
                            println!("{}", out);
                        }
                        MetricsCommands::Query {
                            namespace,
                            kind,
                            name,
                            limit,
                        } => {
                            let args = serde_json::json!({
                                "namespace": namespace,
                                "kind": kind,
                                "name": name,
                                "limit": limit,
                            });
                            let out =
                                crate::server::handle_metrics_query(&args, vector_store.clone())
                                    .await;
                            println!("{}", out);
                        }
                    },
                    Commands::Graphql { query, namespace } => {
                        let args = serde_json::json!({
                            "query": query,
                            "namespace": namespace,
                        });
                        let out =
                            crate::server::handle_graphql_query_with_auth(
                                &args,
                                &crate::rebac::current_authenticated_principal(),
                                vector_store.clone(),
                            )
                            .await;
                        println!("{}", out);
                    }
                    Commands::Action { action } => {
                        let embedder = build_embedder()?;
                        bind_fallback_serving_descriptor(&vector_store, &embedder);
                        let args = action_command_to_json(&action)?;
                        let out = crate::server::handle_action_with_auth(
                            &args,
                            &crate::rebac::current_authenticated_principal(),
                            embedder.clone(),
                            vector_store.clone(),
                        )
                        .await;
                        println!("{}", out);
                        let parsed: serde_json::Value =
                            serde_json::from_str(&out).unwrap_or_default();
                        if parsed.get("ok").and_then(|v| v.as_bool()) != Some(true) {
                            std::process::exit(1);
                        }
                    }
                    Commands::Scenario { scenario } => {
                        let embedder = build_embedder()?;
                        bind_fallback_serving_descriptor(&vector_store, &embedder);
                        let args = scenario_command_to_json(&scenario)?;
                        let out = crate::server::handle_scenario_with_auth(
                            &args,
                            &crate::rebac::current_authenticated_principal(),
                            embedder.clone(),
                            vector_store.clone(),
                        )
                        .await;
                        println!("{}", out);
                        let parsed: serde_json::Value =
                            serde_json::from_str(&out).unwrap_or_default();
                        if parsed.get("ok").and_then(|v| v.as_bool()) != Some(true) {
                            std::process::exit(1);
                        }
                    }
                    Commands::ObjectView {
                        namespace,
                        id,
                        scenario_id,
                        include_history_limit,
                        evaluate_action_preconditions,
                        max_bytes,
                        principal,
                    } => {
                        let mut args = serde_json::json!({
                            "namespace": namespace,
                            "id": id,
                            "include_history_limit": include_history_limit,
                            "evaluate_action_preconditions": evaluate_action_preconditions,
                            "max_bytes": max_bytes,
                        });
                        if let Some(s) = scenario_id {
                            args["scenario_id"] = serde_json::json!(s);
                        }
                        if let Some(p) = principal {
                            args["principal"] = serde_json::json!(p);
                        }
                        let out = crate::server::handle_object_view_with_auth(
                            &args,
                            &crate::rebac::current_authenticated_principal(),
                            vector_store.clone(),
                        )
                        .await;
                        println!("{}", out);
                        let parsed: serde_json::Value =
                            serde_json::from_str(&out).unwrap_or_default();
                        if parsed.get("ok").and_then(|v| v.as_bool()) != Some(true) {
                            std::process::exit(1);
                        }
                    }
                    Commands::Locate {
                        namespace,
                        query,
                        path_prefix,
                        symbols_only,
                        max_locations,
                        max_bytes,
                        project_root,
                        principal,
                    } => {
                        let mut args = serde_json::json!({
                            "namespace": namespace,
                            "query": query,
                            "symbols_only": symbols_only,
                            "max_locations": max_locations,
                            "max_bytes": max_bytes,
                        });
                        if let Some(p) = path_prefix {
                            args["path_prefix"] = serde_json::json!(p);
                        }
                        if let Some(r) = project_root {
                            args["project_root"] = serde_json::json!(r);
                        }
                        if let Some(p) = principal {
                            args["principal"] = serde_json::json!(p);
                        }
                        let embedder = build_embedder().ok();
                        let out = crate::server::handle_locate_with_auth(
                            &args,
                            Some(&crate::rebac::current_authenticated_principal()),
                            embedder.as_ref(),
                            vector_store.clone(),
                        )
                        .await;
                        println!("{}", out);
                        let parsed: serde_json::Value =
                            serde_json::from_str(&out).unwrap_or_default();
                        if parsed.get("ok").and_then(|v| v.as_bool()) != Some(true) {
                            std::process::exit(1);
                        }
                    }
                    Commands::DiffTour {
                        namespace,
                        diff_file,
                        diff_text,
                        project_root,
                        max_blast_radius_callers,
                        principal,
                    } => {
                        let resolved_diff = if let Some(t) = diff_text {
                            Some(t)
                        } else if let Some(f) = diff_file {
                            if f == "-" {
                                use std::io::Read;
                                let mut buf = String::new();
                                let _ = std::io::stdin().read_to_string(&mut buf);
                                Some(buf)
                            } else {
                                std::fs::read_to_string(&f).ok()
                            }
                        } else {
                            None
                        };
                        let mut args = serde_json::json!({
                            "namespace": namespace,
                            "max_blast_radius_callers": max_blast_radius_callers,
                        });
                        if let Some(d) = resolved_diff {
                            args["diff_text"] = serde_json::json!(d);
                        }
                        if let Some(r) = project_root {
                            args["project_root"] = serde_json::json!(r);
                        }
                        if let Some(p) = principal {
                            args["principal"] = serde_json::json!(p);
                        }
                        let out = crate::server::handle_diff_tour_with_auth(
                            &args,
                            Some(&crate::rebac::current_authenticated_principal()),
                            vector_store.clone(),
                        )
                        .await;
                        println!("{}", out);
                        let parsed: serde_json::Value =
                            serde_json::from_str(&out).unwrap_or_default();
                        if parsed.get("ok").and_then(|v| v.as_bool()) != Some(true) {
                            std::process::exit(1);
                        }
                    }
                    Commands::Insights {
                        namespace,
                        action,
                        name,
                        title,
                        query_kind,
                        query,
                        path_prefix,
                        from_ts,
                        to_ts,
                        backfill_points,
                        principal,
                    } => {
                        let mut args = serde_json::json!({
                            "namespace": namespace,
                            "action": action,
                        });
                        if let Some(v) = name {
                            args["name"] = serde_json::json!(v);
                        }
                        if let Some(v) = title {
                            args["title"] = serde_json::json!(v);
                        }
                        if let Some(v) = query_kind {
                            args["query_kind"] = serde_json::json!(v);
                        }
                        if let Some(v) = query {
                            args["query"] = serde_json::json!(v);
                        }
                        if let Some(v) = path_prefix {
                            args["path_prefix"] = serde_json::json!(v);
                        }
                        if let Some(v) = from_ts {
                            args["from_ts"] = serde_json::json!(v);
                        }
                        if let Some(v) = to_ts {
                            args["to_ts"] = serde_json::json!(v);
                        }
                        if let Some(v) = backfill_points {
                            args["backfill_points"] = serde_json::json!(v);
                        }
                        if let Some(v) = principal {
                            args["principal"] = serde_json::json!(v);
                        }
                        let out = crate::server::handle_insights_with_auth(
                            &args,
                            Some(&crate::rebac::current_authenticated_principal()),
                            vector_store.clone(),
                        )
                        .await;
                        println!("{}", out);
                        let parsed: serde_json::Value =
                            serde_json::from_str(&out).unwrap_or_default();
                        if parsed.get("ok").and_then(|v| v.as_bool()) != Some(true) {
                            std::process::exit(1);
                        }
                    }
                    Commands::Taxonomy { taxonomy } => {
                        let embedder = build_embedder()?;
                        bind_fallback_serving_descriptor(&vector_store, &embedder);
                        let args = taxonomy_command_to_json(&taxonomy)?;
                        let out = crate::server::handle_taxonomy_cli(
                            &args,
                            embedder.clone(),
                            vector_store.clone(),
                        )
                        .await;
                        println!("{}", out);
                        let parsed: serde_json::Value =
                            serde_json::from_str(&out).unwrap_or_default();
                        if parsed.get("ok").and_then(|v| v.as_bool()) != Some(true) {
                            std::process::exit(1);
                        }
                    }
                    Commands::OntologyCatalog { catalog } => {
                        let args = ontology_catalog_command_to_json(&catalog);
                        let out = crate::handlers::ontology_catalog::handle_ontology_catalog(
                            &args,
                            vector_store.clone(),
                        )
                        .await;
                        println!("{}", out);
                        let parsed: serde_json::Value =
                            serde_json::from_str(&out).unwrap_or_default();
                        if parsed.get("ok").and_then(|v| v.as_bool()) != Some(true) {
                            std::process::exit(1);
                        }
                    }
                    Commands::Doctor { namespace } => {
                        run_doctor(&read, namespace.as_deref()).await?;
                    }
                    Commands::MigrateTaxonomyIds { namespace, dry_run } => {
                        run_migrate_taxonomy_ids(vector_store.clone(), namespace.as_deref(), dry_run)
                            .await?;
                    }
                    Commands::Laya { .. } => {
                        unreachable!("handled before store open")
                    }
                    Commands::Namespaces => {
                        run_namespaces(&read).await?;
                    }
                    Commands::List { namespace } => {
                        run_list(&read, &namespace).await?;
                    }
                    // Reached only through the fallback; the dedicated Status
                    // arm exits before the store opens.
                    Commands::Status => unreachable!("handled before store open"),
                    Commands::IngestScip {
                        scip_path,
                        namespace,
                    } => {
                        reject_reserved_ingest_destination(&namespace)?;
                        let report = crate::parser::scip::ingest_scip_index(
                            vector_store.clone(),
                            &namespace,
                            std::path::Path::new(&scip_path),
                        )
                        .await?;
                        println!("{}", serde_json::to_string_pretty(&report)?);
                    }
                    Commands::Ingest {
                        dir,
                        namespace,
                        schema_path,
                        dry_run: _,
                        dry_run_mode: _,
                    } => {
                        // Refuse a reserved staging destination before the
                        // fallback store is prepared or `clear_ingested` can
                        // run: clearing is destructive and must never touch a
                        // namespace the operator was never allowed to name.
                        reject_reserved_ingest_destination(&namespace)?;
                        let embedder = build_embedder()?;
                        prepare_fallback_write_store(&vector_store, &embedder, &namespace)
                            .await?;
                        let dir = cli_ingest_root(&dir);
                        let dir_path = std::path::Path::new(&dir);
                        let schema_str = if let Some(path) = schema_path {
                            std::fs::read_to_string(&path).unwrap_or_else(|e| {
                                eprintln!("Failed to read schema from {}: {}", path, e);
                                std::process::exit(1);
                            })
                        } else {
                            include_str!("schema.json").to_string()
                        };

                        let schema = match crate::parser::schema::ParserSchema::load(&schema_str) {
                            Ok(s) => s,
                            Err(e) => {
                                eprintln!("Failed to load schema: {}", e);
                                return Err(e);
                            }
                        };
                        // Opt-in pre-ingest hygiene: drop the ingester-owned
                        // rows (and their lexical docs) so the rebuild starts
                        // from a clean tree, then surface the generation
                        // bookkeeping query alongside it.
                        if std::env::var("NEUROSTRATA_CLEAR_BEFORE_INGEST").is_ok() {
                            vector_store.clear_ingested(&namespace).await?;
                            if let Err(e) = vector_store.generation_nodes(&namespace, 0).await {
                                tracing::debug!("generation_nodes(0) probe note: {e}");
                            }
                        }
                        println!(
                            "Ingesting AST from {:?} into namespace '{}'",
                            dir_path, namespace
                        );
                        crate::parser::ingest::ingest_directory(
                            dir_path,
                            &schema,
                            embedder,
                            vector_store.clone(),
                            &namespace,
                            // The CLI has nowhere to report progress to: it
                            // is already printing each file as it goes.
                            None,
                            &[],
                        )
                        .await?;
                        println!("Ingestion complete.");
                    }
                    Commands::ExportGraph {
                        exclude_superseded,
                        include_archived,
                        clear,
                        source_id: cli_source_id,
                        ..
                    } => {
                        let target_path = graph_target
                            .as_ref()
                            .expect("export graph target resolved before direct dispatch");
                        println!("Exporting Memory Graph to {}", target_path.display());
                        if let Some(parent) = target_path
                            .parent()
                            .filter(|parent| !parent.as_os_str().is_empty())
                        {
                            std::fs::create_dir_all(parent)?;
                        }
                        vector_store.init("global").await?;
                        // A4 wire: refuse to export a stale graph. The
                        // `export_freshness_dirty` subscriber writes one
                        // sentinel row per namespace it sees mutate; this
                        // reads them and exits 1 if any is still dirty. An
                        // operator who has confirmed the export is current
                        // can flip the flag's `dirty` field to false; the
                        // gate trusts the flag, not its own clock.
                        if clear
    && let Err(e) = crate::events::clear_export_freshness(&*vector_store).await {

                                eprintln!("Warning: failed to clear export freshness: {e}");
                            }
                        if let Err(why) =
                            crate::events::check_export_freshness(&*vector_store).await
                        {
                            eprintln!("{why}");
                            std::process::exit(1);
                        }
                        // Superseded rows are exported marked (`superseded`,
                        // `superseded_by`) unless --exclude-superseded drops them.
                        // Tombstoned rows are excluded unless --include-archived
                        // asks for them; the same default-with-escape-hatch shape
                        // the search and snapshot read surfaces use.
                        let anchor_root = std::env::var_os("NEUROSTRATA_ANCHOR_ROOT")
                            .map(std::path::PathBuf::from);
                        // AW-A2: `--source-id <id>` on the CLI scopes the
                        // export just like the env var it falls back to.
                        let source_id = cli_source_id
                            .clone()
                            .or_else(|| std::env::var("NEUROSTRATA_SOURCE_ID").ok());
                        let anchor_override = crate::source_context::scoped_anchor_override(
                            anchor_root.as_deref(),
                            source_id.as_deref(),
                        );
                        let graph_data = vector_store
                            .export_graph(
                                !exclude_superseded,
                                include_archived,
                                &config.project_contexts,
                                anchor_override.as_ref(),
                            )
                            .await?;
                        std::fs::write(target_path, serde_json::to_string_pretty(&graph_data)?)?;
                        println!("Graph exported successfully.");
                        if let Err(e) = crate::events::clear_export_freshness(&*vector_store).await {
                            eprintln!("Warning: failed to clear export freshness: {e}");
                        }
                    }
                    Commands::VaultSync {
                        action,
                        namespace,
                        vault_path,
                        output_dir,
                        principal,
                    } => {
                        use crate::vault_ld::vault_sync::handle_vault_sync;
                        let args = serde_json::json!({
                            "action": action,
                            "namespace": namespace,
                            "vault_path": vault_path,
                            "output_dir": output_dir,
                            "principal": principal,
                        });
                        let embedder = build_embedder()?;
                        let response = handle_vault_sync(
                            &args,
                            vector_store.clone(),
                            embedder,
                            None,
                            None,
                        )
                        .await;
                        println!("{}", response);
                    }
                    Commands::NormalizeMetadata { namespace } => {
                        let embedder = build_embedder()?;
                        prepare_fallback_write_store(&vector_store, &embedder, &namespace)
                            .await?;
                        use crate::store::ladybug::KnownIds;
                        let all = vector_store.list(&namespace, None, None).await?;
                        let ingested_ids: Vec<String> = all
                            .iter()
                            .filter(|m| m.payload.user_id == "auto-ingestor")
                            .map(|m| m.id.clone())
                            .collect();
                        let known = KnownIds::new(ingested_ids.iter().map(|s| s.as_str()));
                        let mut scanned = 0usize;
                        let mut updated = 0usize;
                        let mut skipped = 0usize;
                        for mem in &all {
                            if !crate::events::subscribers::post_ingest_normalize::is_normalizable_declaration_row(mem) {
                                skipped += 1;
                                continue;
                            }
                            scanned += 1;
                            let (vector, mut payload) = match vector_store.get(&namespace, &mem.id).await? {
                                Some(v) => v,
                                None => continue,
                            };
                            let mut metadata = payload.metadata.clone();
                            if !metadata.is_object() {
                                skipped += 1;
                                continue;
                            }
                            // The same rewrite the post-ingest pass runs, so both
                            // store plain `ns::path` targets and migrate pinned ones.
                            let changed = crate::events::subscribers::post_ingest_normalize::normalize_payload_metadata(
                                &known,
                                &namespace,
                                &mut metadata,
                            );
                            if !changed {
                                continue;
                            }
                            payload.metadata = metadata;
                            vector_store.upsert(&namespace, &mem.id, vector, payload).await?;
                            updated += 1;
                        }
                        println!(
                            "Scanned {} memories, updated {} ({} skipped as ingested/code nodes).",
                            scanned, updated, skipped
                        );
                    }
                    Commands::RepairHygiene { namespace, all } => {
                        use crate::store::ladybug::LadybugStore;
                        let direct =
                            crate::traits::VectorStore::as_any(vector_store.as_ref())
                                .downcast_ref::<LadybugStore>()
                                .ok_or_else(|| {
                                    anyhow::anyhow!("repair-hygiene requires LadybugStore backend")
                                })?;
                        if all {
                            let namespaces = vector_store.list_namespaces().await?;
                            let mut total_shape = 0usize;
                            let mut total_dangling = 0usize;
                            for ns in &namespaces {
                                let (fixed_shape, fixed_dangling) =
                                    direct.repair_namespace_hygiene(ns).await?;
                                total_shape += fixed_shape;
                                total_dangling += fixed_dangling;
                            }
                            println!(
                                "Namespace hygiene repaired across {} namespaces: {} shape fixes, {} dangling fixes.",
                                namespaces.len(),
                                total_shape,
                                total_dangling
                            );
                        } else {
                            let ns = namespace.ok_or_else(|| anyhow::anyhow!("Provide <NAMESPACE> or --all"))?;
                            let (fixed_shape, fixed_dangling) =
                                direct.repair_namespace_hygiene(&ns).await?;
                            println!("Namespace hygiene repaired: {} shape fixes, {} dangling fixes.", fixed_shape, fixed_dangling);
                        }
                    }
                    Commands::Delete { namespace, id } => {
                        vector_store.delete(&namespace, &id).await?;
                        println!("Memory deleted successfully.");
                    }
                    Commands::Archive { namespace, id } => {
                        let embedder = build_embedder()?;
                        prepare_fallback_write_store(&vector_store, &embedder, &namespace)
                            .await?;
                        // The same handler `neurostrata_archive_memory` calls,
                        // so the CLI and the tool cannot disagree about what
                        // "archived" means -- and as the trusted local
                        // principal, so the handler's access-list gate sees
                        // the configured identity rather than `anonymous`.
                        let outcome =
                            archive_from_cli(&namespace, &id, vector_store.clone()).await;
                        // The exit code comes from the variant, not from
                        // reading the handler's sentence for a prefix: a
                        // refusal printed on stderr must not report success to
                        // a script.
                        if outcome.is_archived() {
                            println!("{}", outcome);
                        } else {
                            eprintln!("{}", outcome);
                            std::process::exit(1);
                        }
                    }
                    Commands::Move {
                        source_namespace,
                        id,
                        target_namespace,
                    } => {
                        // One statement that changes the namespace. Copying to the
                        // target and deleting from the source removed the only copy,
                        // because upsert never rewrites a row's namespace.
                        match vector_store
                            .relocate(&id, &source_namespace, &target_namespace)
                            .await?
                        {
                            crate::traits::RelocateOutcome::Moved => {
                                println!(
                                    "Moved {} from '{}' to '{}'.",
                                    id, source_namespace, target_namespace
                                );
                            }
                            crate::traits::RelocateOutcome::SameNamespace => {
                                println!("{} is already in '{}'.", id, source_namespace);
                            }
                            crate::traits::RelocateOutcome::NotFound => {
                                eprintln!(
                                    "No memory with id {} in namespace {}.",
                                    id, source_namespace
                                );
                                std::process::exit(1);
                            }
                            crate::traits::RelocateOutcome::Ingested => {
                                eprintln!(
                                    "{} was written by directory ingestion for '{}' and cannot be moved; ingest the directory into '{}' instead.",
                                    id, source_namespace, target_namespace
                                );
                                std::process::exit(1);
                            }
                        }
                    }
                    Commands::Add {
                        namespace,
                        memory_type,
                        content,
                        location,
                    } => {
                        let embedder = build_embedder()?;
                        prepare_fallback_write_store(&vector_store, &embedder, &namespace)
                            .await?;
                        let vector = embedder.embed(&content).await?;
                        let payload = crate::traits::MemoryPayload {
                            content: content.clone(),
                            memory_type: memory_type.clone(),
                            location: location.unwrap_or_default(),
                            user_id: "system".to_string(),
                            agent_name: Some("NeuroStrata".to_string()),
                            location_lines: "".to_string(),
                            metadata: serde_json::json!({}),
                        };
                        let id = uuid::Uuid::new_v4().to_string();
                        vector_store
                            .upsert(&namespace, &id, vector, payload)
                            .await?;
                        println!("Memory added successfully with ID: {}", id);
                    }
                    Commands::Edit {
                        namespace,
                        id,
                        new_namespace,
                        content,
                        location,
                    } => {
                        let embedder = build_embedder()?;
                        prepare_fallback_write_store(&vector_store, &embedder, &namespace)
                            .await?;
                        match crate::server::edit_memory(
                            &*vector_store,
                            &*embedder,
                            &namespace,
                            &id,
                            &new_namespace,
                            &content,
                            &location,
                        )
                        .await?
                        {
                            crate::server::EditOutcome::Edited => {
                                println!("Successfully edited memory {}", id)
                            }
                            crate::server::EditOutcome::NotFound => {
                                eprintln!("No memory with id {} in namespace {}.", id, namespace);
                                std::process::exit(1);
                            }
                            crate::server::EditOutcome::Ingested => {
                                eprintln!(
                                    "{} was written by directory ingestion, so the next ingest would overwrite an edit. Change the file and ingest again instead.",
                                    id
                                );
                                std::process::exit(1);
                            }
                        }
                    }
                    Commands::SetMetadata {
                        namespace,
                        id,
                        metadata,
                    } => {
                        let embedder = build_embedder()?;
                        prepare_fallback_write_store(&vector_store, &embedder, &namespace)
                            .await?;
                        let new_metadata: serde_json::Value = serde_json::from_str(&metadata)
                            .map_err(|e| anyhow::anyhow!("Invalid JSON metadata: {}", e))?;
                        match crate::server::set_metadata(
                            &*vector_store,
                            &namespace,
                            &id,
                            new_metadata,
                            "admin",
                        )
                        .await?
                        {
                            crate::server::MetadataOutcome::Updated => {
                                println!("Successfully updated metadata for memory {}", id)
                            }
                            crate::server::MetadataOutcome::NotFound => {
                                eprintln!("No memory with id {} in namespace {}.", id, namespace);
                                std::process::exit(1);
                            }
                            crate::server::MetadataOutcome::Ingested => {
                                eprintln!(
                                    "{} was written by directory ingestion and cannot be updated.",
                                    id
                                );
                                std::process::exit(1);
                            }
                        }
                    }
                    // Handled above, before the database is ever opened.
                    Commands::Daemon { .. }
                    | Commands::Shutdown
                    | Commands::Run { .. }
                    | Commands::SynapticMesh { .. }
                    | Commands::Backup { .. }
                    | Commands::Restore { .. }
                    | Commands::Task { .. }
                    | Commands::Setup { .. }
                    | Commands::ProjectContext { .. }
                    | Commands::BusMetrics
                    | Commands::Kge { .. }
                    | Commands::DocGate { .. }
                    | Commands::Workflow { .. }
                    | Commands::DataConnector { .. }
                    | Commands::Hooks { .. }
                    | Commands::Bench { .. }
                    | Commands::SemanticEval { .. }
                    | Commands::Namespace { .. }
                    | Commands::Root { .. }
                    // THE OUTER match already handles Learn (src/main.rs ~2822);
                    // this inner catch-all can never see it.
                    | Commands::Learn { .. } => unreachable!(),
                }
                if vector_store.is_dirty()
                    && let Err(e) = vector_store.checkpoint().await
                {
                    tracing::warn!("final CLI checkpoint failed: {e}");
                }
            }
        }
    }

    Ok(())
}
