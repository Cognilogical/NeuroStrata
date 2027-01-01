# 💻 NeuroStrata CLI Reference (`neurostrata-mcp`)

NeuroStrata provides a standalone compiled CLI binary (`neurostrata-mcp`) alongside its HTTP/stdio MCP daemon mode for direct administration, graph inspection, task-gate verification, team mesh synchronization, and local model lifecycle management.

> [!WARNING] > **Single-Writer Database Lock:** LadybugDB enforces single-process write access. Commands that mutate the store directly on disk (`delete`, `move`, `add`, `edit`, `archive`) require the daemon to be stopped (`neurostrata-mcp shutdown`), whereas daemon-proxied commands (`status`, `doctor`, `bus-metrics`, `backup`, `ingest`, `export-graph`, `task import`) communicate with a live daemon automatically when one is running.

---

## 1. Core Daemon & Setup Commands

### `daemon`

Starts the NeuroStrata MCP server (HTTP loopback on `127.0.0.1:34343` by default and/or stdio transport). The daemon and every first-party client (CLI commands, MCP proxy, setup health checks) resolve one bind/dial address: global `--addr <host:port>` (accepted before or after the subcommand) > `NEUROSTRATA_DAEMON_ADDR` > `NEUROSTRATA_DAEMON_PORT` (port-only override applied to the config-file host, or to the default host when no config field is set) > config `daemon_addr` > default `127.0.0.1:34343`. Only numeric loopback addresses (`127.0.0.0/8` and `::1`) are accepted; `localhost` and non-loopback values are refused with a `loopback-only` error naming the source before the daemon binds or a client dials. Port 0 is refused at every rung, because clients and health checks cannot reach the OS-assigned ephemeral port. `status` and daemon startup report the resolved address and deciding source as `<addr> (source: <source>)`. A CLI or environment override is recorded as `--addr` in the service unit installed by `setup`, because a service does not inherit the shell environment; a config-file or default address is resolved by the daemon itself. Only one daemon instance may hold the store lock at a time. When a CLI command auto-starts the daemon, the detached process does not inherit the starting session's identity environment; caller session identity is supplied per request; a task held by a live session cannot be claimed again, and the OpenCode, Claude, Codex, OpenClaw and Hermes plugins stamp the caller's real id (the GitHub CLI install wires no `preToolUse`). File-governance MCP calls accept absolute paths, resolving equivalent relative and absolute spellings against the caller and registered project roots; pending file-touch recall requires `request_id` unless control-only (settled/forget only, no files). The daemon's startup completion-outbox recovery pass stays armed after a clean pass so a later emit failure is replayed without restart (ns-748). See [MCP & HTTP API](mcp-and-http-api.md).

```bash
neurostrata-mcp daemon
neurostrata-mcp daemon --addr 127.0.0.1:34344
NEUROSTRATA_DAEMON_ADDR=127.0.0.1:34344 neurostrata-mcp daemon
```

#### stdio MCP proxy (no subcommand)

Running `neurostrata-mcp` with no subcommand starts the stdio MCP proxy on the same resolved address the daemon and every first-party client use. It answers `initialize` and `tools/list` locally with no pre-handshake health wait, so a client that connects before the daemon is up still gets its tool list from the proxy's own compiled catalogue. Forwarded tool calls go to the daemon: when no client holds the store lock the proxy spawns a detached daemon first and leaves any existing lock holder alone, and a forwarded call that fails to reach the daemon is retried. `server/discover` is not a daemon tool, so the proxy answers it locally with JSON-RPC error `-32601` (method not found).

A proxy that starts while another process holds the store lock (`StartingElsewhere`) never spawns a second daemon: if the lock holder exits or releases the lock before the daemon answers, the proxy stops waiting early once it reads the lock as free, and reports that the lock is now free, instead of waiting out the full startup budget (~600 s by default).

The store lock is an operating-system lock on the open lock file. A child process forked at the moment the lock is released shares that open file until it starts its own program, so a just-released lock can read as held for that moment. A proxy that reads the lock as held then does not start a daemon; if no other process starts one, start the proxy again.

#### Running two instances on one host

Each instance needs its own store and token/config directory (a separate `HOME` is the simplest isolation) and a distinct loopback address. A default instance and a second instance on `127.0.0.1:34344` can run at the same time; neither reads the other's store:

```bash
# Instance A: default HOME, store, token, and address 127.0.0.1:34343
neurostrata-mcp daemon

# Instance B: isolated HOME/config/store and address 127.0.0.1:34344
mkdir -p /tmp/neurostrata-b/.config/neurostrata
cat > /tmp/neurostrata-b/.config/neurostrata/config.json <<'JSON'
{"db_path": "/tmp/neurostrata-b/store.db", "daemon_addr": "127.0.0.1:34344"}
JSON
HOME=/tmp/neurostrata-b neurostrata-mcp --addr 127.0.0.1:34344 daemon

# Clients for instance B use the same HOME and address:
HOME=/tmp/neurostrata-b neurostrata-mcp --addr 127.0.0.1:34344 status
```

`NEUROSTRATA_DAEMON_ADDR` or `NEUROSTRATA_DAEMON_PORT` can replace `--addr`/`daemon_addr` for instance B; the config field alone also works when the clients share that `HOME`. The MCP proxy (no subcommand) uses the same resolved address, so `HOME=/tmp/neurostrata-b neurostrata-mcp --addr 127.0.0.1:34344` proxies to instance B. Never point two daemons at the same store file.

Two pieces stay default-port only (a known limitation, scoped out of this change). The systemd backup timer (`scripts/backup.sh`) reads only `NEUROSTRATA_DAEMON_PORT` (default `34343`) for its health check and does not use the shared resolver, so an instance on an alternate address must not rely on that timer until `scripts/backup.sh` resolves the shared address: use the default-port instance for backups, or disable or adjust the backup timer for the alternate instance. Harness plugins also default their `endpoint` to `http://127.0.0.1:34343/mcp`; for a second instance, configure each harness plugin's `endpoint` setting to the alternate address (see [Harness Plugins](../extend/harness-plugins.md)).

Startup fails before any hook, daemon, or database work when the retired `NEUROSTRATA_BUFFER_POOL_MB` variable is set or the loaded config contains `storage_hygiene.buffer_pool_mb`. The error names the exact byte replacement: `NEUROSTRATA_BUFFER_POOL_BYTES=<mb * 1048576>` or `store.buffer_pool_bytes=<mb * 1048576>`. The megabyte spellings are recognized only to produce that error, never as pool configuration; bytes-only settings govern (`neurostrata-o6d1`, `#414`). See [Building](ops/building.md).

The daemon keeps its idle database threads until it stops, because the engine does not free the memory of a thread that has ended (`#904`); reads after an idle pause reuse the same blocking threads, and the regression test keeps one connection and prepared statements per thread so the memory assertion is stable (`neurostrata-7c8t`).

### `status`

Read-only preflight check reporting store health, lock holder, and whether the running daemon matches the on-disk binary build. The daemon line names the resolved address and deciding source, for example `daemon: listening on 127.0.0.1:34344 (source: --addr), answering`.

```bash
neurostrata-mcp status
```

- **Exit `0`:** Healthy daemon running the current build.
- **Exit `1`:** No daemon running; lock is free.
- **Exit `2`:** Lock held but daemon is busy or shutting down.
- **Exit `3`:** Stale daemon build running; restart with `neurostrata-mcp shutdown && neurostrata-mcp daemon`.

### `shutdown`

Gracefully checkpoints the database and stops the running daemon.

```bash
neurostrata-mcp shutdown
```

### `setup`

Installs or refreshes the user-level background service (`systemd` on Linux, `launchd` on macOS) and initializes default configuration under `~/.config/neurostrata/`.

```bash
neurostrata-mcp setup
```

---

## 2. Namespace & Memory Management

### `namespaces`

Lists all initialized memory namespaces in the database.

```bash
neurostrata-mcp namespaces
```

### `list`

Prints all active memory nodes stored in a namespace.

```bash
neurostrata-mcp list <namespace>
```

### `add`

Directly embeds and stores a new memory node in a namespace.

```bash
neurostrata-mcp add <namespace> <type> <content> [location]
```

_Example:_

```bash
neurostrata-mcp add my-rust-project rule "Avoid unwrap() in library modules" "src/lib.rs"
```

### `edit`

Modifies an existing memory node's namespace, content, and location anchor.

```bash
neurostrata-mcp edit <namespace> <id> <new_namespace> <content> <location>
```

### `archive`

Tombstones a memory by ID (`metadata.archived: true`) without deleting its historical audit record. Refuses `global` without `--allow-global`. It runs as the configured local principal (`NEUROSTRATA_PRINCIPAL`, else `default_principal` from `~/.config/neurostrata/config.json`, else `anonymous`): a memory carrying `metadata.visible_to` is archived only when that principal may write it, and `NEUROSTRATA_STRICT_REBAC` forces `anonymous`, which refuses such a row exactly as if it did not exist.

```bash
neurostrata-mcp archive <namespace> <id> [--allow-global]
```

### `move`

Copies a memory node into a target namespace and removes the original row. Used to consolidate split namespace spellings reported by `doctor`.

```bash
neurostrata-mcp move <source_namespace> <id> <target_namespace>
```

### `delete`

Permanently deletes a single memory node by ID. Deliberately restricted to the CLI so an autonomous agent cannot invoke it via MCP.

```bash
neurostrata-mcp delete <namespace> <id>
```

---

## 3. Codebase Ingestion & Graph Export

### `ingest` & `ingest-scip`

Scans a source directory with the six-language Tree-sitter AST engine (`rust`, `typescript`, `tsx`, `python`, `go`, `java`), extracts structural symbols (`function`, `class`, `struct`, `interface`, `trait`, `method`, `calls`, `imports`), and indexes them into the namespace, or ingests a precomputed SCIP index (`ingest-scip`).

```bash
neurostrata-mcp ingest <dir_path> <namespace> [schema_path]
neurostrata-mcp ingest-scip <scip_path> <namespace>
```

_Example:_

```bash
neurostrata-mcp ingest ./src my-rust-project
```

Namespaces that begin with `__neurostrata_ingest_stage__` are reserved for internal staging. Both `ingest` and `ingest-scip` refuse them before the directory or index is read, before the fallback store is prepared, and before `NEUROSTRATA_CLEAR_BEFORE_INGEST` can clear any stored rows. The dry-run form applies the same refusal before walking the tree, so a reserved destination is never probed. Once an ingest has started, a refusal or failure is recorded as failed in the enrichment registry instead of being left active until the stale-lock timeout.

### `project-context` & `export-graph`

Binds stable source identifiers to `.NeuroStrata` project markers and exports the relational memory graph as JSON for the Obsidian canvas.

```bash
neurostrata-mcp project-context bind <source-id> <marker-path>
neurostrata-mcp project-context list
neurostrata-mcp project-context unbind <source-id>

neurostrata-mcp export-graph [output_json_path] [--source-id <id>] [--exclude-superseded] [--include-archived]
```

- Enforces the **Export-Freshness Gate**: refuses when a namespace has unexported mutations marked `dirty: true` until reconciled.
- Excludes tombstoned (`archived: true`) rows by default unless `--include-archived` is passed.

---

## 4. Central Executive Task Gates & Hooks

### `task gate`

Runs the Central Executive enforcement check over a namespace. Executed automatically by `.git/hooks/pre-push`; a missing checker or non-zero gate result now blocks the push. The CLI's daemon request has a 60-second timeout so a healthy but busy shared store can finish; a timeout remains an infrastructure error and blocks under `--strict`.

```bash
neurostrata-mcp task gate <namespace> [--strict] [--self-test] [--rev <commit> [--ref <refs/heads/branch>]]
```

- **Exit `0`:** Clean; zero blocking violations.
- **Exit `1`:** Blocking violation detected (`in_progress` task, `done` task without an `EXTRACTED_FROM` memory, or `P0` task open > 24h).
- **Exit `2`:** Infrastructure error (blocks when `--strict` is set).
- `--self-test`: Verifies the gate engine against an in-memory planted-violation fixture without touching the database.
- `--rev <commit>`: gates that commit instead of the checkout. Under `--strict` the doc check reads only the committed range ending at it (`<merge-base of origin/main and the commit>..commit`), so the changed paths and a watched file's added lines leave out uncommitted files. When the commit has a `docs/manifest.json` (the doc check runs only then), a commit with no knowable range is refused (`doc_gate:no_committed_range`), as is a range git cannot list (`doc_gate:changed_set_unreadable`). Every doc file check (the manifest, the docs layout, tier files and target docs) runs on a copy of that commit's `docs/` folder, so the checkout's docs never count and a doc the commit deletes or empties is missing (`doc_gate:docs_unreadable` if git cannot copy them, or, when the commit has a manifest, if it has a symlink under `docs/`, which the copy does not follow). The task-coverage script's Lean checks still read the working tree. `--ref` names the local branch being pushed: it scopes the in-progress claim check and names the upstream used when there is no merge base. The pre-push hook passes `--rev` for each ref it pushes, plus `--ref` for a branch; it gates nothing for a push of deletes only, and gates the checkout only when git hands it no refs. If the checkout's `scripts/task-coverage-gate.sh` predates `--rev`, the hook says so and runs it once on the checkout.

### `task validate`

Advisory twin of `task gate`. Prints the full JSON/human readiness report (`violations`, `stale`, `unextracted_done`, `dangling_edges`, `counts`) and always exits `0`.

The link diagnostics `dangling_edges` and `shape_warnings` come only from the daemon, and a link check that fails there leaves its field out. When no daemon answers within 10 seconds, the command reads the database directly and prints the metadata gate report without those two fields, if it can open the store; a daemon still holding the store, or a store that is locked or busy, gives an error line in place of the report.

```bash
neurostrata-mcp task validate <namespace>
```

### `task import`

Idempotently imports legacy JSONL task records into the Central Executive store.

```bash
neurostrata-mcp task import <namespace> --from-beads <path>
```

On success it prints one summary line: `Imported {created} new task(s) into '{namespace}'; skipped {skipped_existing} already imported; {non_issue_lines} non-issue line(s), {malformed_lines} malformed line(s); {redactions} secret(s) redacted.` The trailing redaction count is the number of secrets the scanner stripped from the imported records before they were written.

### `hooks install`

Installs `.git/hooks/pre-push` (strict task gate) and `.git/hooks/pre-commit` (graph-query ledger) plus detected agent harness plugins.

```bash
neurostrata-mcp hooks install [--force] [--namespace <ns>]
```

It also writes the project marker `.NeuroStrata/config.json` at the main checkout's top, for `--namespace` or, without it, for the one namespace the harness configs, `NEUROSTRATA_NAMESPACE` and `.NeuroStrata/session_queries.json` agree on (never the folder name). When they name none or disagree, it writes no marker, still installs the hooks, and lists the candidates. When the namespace's cached root is a subfolder, or the change would stop memories matching, it writes no marker and says which `root set` to run. When another namespace's marker covers the folder, or it runs inside a split subfolder of another namespace, it installs nothing (exit 1). When the marker is in place but the cached root could not be set, it installs the hooks, prints why on stderr and exits 1. `--namespace` is also written into every harness config; without it, a namespace that a marker now covers the checkout for goes into configs that name none. Detected harness hook files (`.claude/settings.local.json`, `.codex/hooks.json`, `.github/hooks/neurostrata.json`, and `.opencode/opencode.json`) are wired idempotently for tool-guard, session lifecycle, and Working-Set GC prompt/context hooks. See [Project root](ops/project-root.md).
The pre-push hook gates the project's configured namespace (see `namespace resolve`) and the checkout's folder name when that is a valid namespace; the pre-commit hook records against the configured namespace. The pre-push hook blocks the push when `neurostrata-mcp` is missing, when `namespace resolve` fails, or when the gate exits with anything other than 0 or 1.

### `hooks install-pre-commit`

Installs only the pre-commit hook in the folder git runs hooks from (`core.hooksPath` is honored). The hook warns when a staged file has no recorded lookup in `.NeuroStrata/session_queries.json`. When the project has `scripts/check-staged-quality.sh`, the hook runs it first, and a nonzero exit blocks the commit. It writes no task row.

```bash
neurostrata-mcp hooks install-pre-commit
```

### `namespace resolve`

Prints the namespace configured for a project. Order: the `namespace` of the project marker `.NeuroStrata/config.json` found from `dir` upward, then the primary CLI-agent harness's plugin config `.NeuroStrata/plugins/<harness>/neurostrata.json`, else `NEUROSTRATA_NAMESPACE` in that harness's local settings JSON (its `env` block, else a hook command in the installer's exact form `NEUROSTRATA_NAMESPACE=<ns> node "<runner>"` that runs the installer's plugin hook), then `namespace` in the other detected CLI-agent harness plugin configs, read from `dir` itself, then its checkout, else from the main checkout of a linked worktree; then `NEUROSTRATA_NAMESPACE` in the environment (surrounding quotes dropped); then the `namespace` field of `.NeuroStrata/session_queries.json`; the main checkout's folder name last (outside git, the same files in `dir` itself, then its folder name). A namespace is letters, digits, `-`, `_`, `.` and `:`, starting with a letter or digit; any other value is skipped, and a config value in quotes is not one. When harness configs name different namespaces and no marker decides, it prints a warning on stderr and uses the first in the order above (the primary harness, then the other detected harnesses in detection order). Namespaces that differ only in letter case are the same namespace. It exits non-zero with an error on stderr, so the `pre-push` hook blocks the push, when `dir` does not exist, when the project marker or a harness config exists but cannot be read or parsed (a UTF-8 byte order mark included; the error names the file), or when nothing names a namespace and the folder name is not one (a space in it, say). A relative `dir` is taken against the current directory. It opens no database and starts no daemon. The `pre-push` and `pre-commit` hooks use it; the `pre-commit` hook also sets the ledger's `namespace` field to its answer, and when the lookup fails it falls back to the ledger's field, then the folder name, with the lookup's error left on stderr.

`hooks install`, `get_snapshot`'s hook refresh and the daemon's startup install refresh the harness plugin files. Apart from `hooks install`'s `--namespace` or marker namespace (above), they write a namespace into a harness config only when it came from a harness config or, for `hooks install` and the CLI, `NEUROSTRATA_NAMESPACE` (the daemon does not read its own environment: one daemon serves every project); a ledger or folder-name answer is never written there. Each config keeps a usable namespace it already names, a config that cannot be read is left as it is, and a config with no namespace to write is written without one (the runner finds the namespace when it runs). Config files are written through a temporary file and a rename. When the project marker cannot be read, `hooks install` and `get_snapshot`'s refresh write no new namespace into any config and say so; the daemon's startup install logs one warning naming the file and keeps each config's own namespace.

```bash
neurostrata-mcp namespace resolve [dir]
neurostrata-mcp namespace resolve --pushed [dir]
```

With `--pushed` it reads the pre-push hook's stdin (`<local ref> <local sha> <remote ref> <remote sha>` lines) and prints, one per line, every namespace the push must pass the task gate for: the checkout's folder name, the resolved namespace, the namespace of the marker over each path the pushed commits change, read from the pushed commit, and the namespace a marker the push deletes or changes named at the remote tip. It exits 1 on an unreadable marker on a pushed path, on a stdin line it cannot read, or when a committed and an untracked marker disagree.

### `root show`, `root set` & `root audit`

Read and write the project marker `.NeuroStrata/config.json` (see [Project root](ops/project-root.md)).

```bash
neurostrata-mcp root show [dir]
neurostrata-mcp root audit [dir] [--namespace <ns>] [--for-root <path>] [--json]
neurostrata-mcp root set <dir> --namespace <ns> [--source-id <id>] [--replace] [--force]
```

- `root show` (read-only): the marker that applies to `dir` (default: the current folder) and how it was found, its namespace and `source_id`, whether git tracks it (`unknown` when git fails), the cached root, other markers below the marker root (in a linked worktree also those only in the main checkout, labeled), and project-context bindings to missing folders (`unknown` when the user config cannot be read). It notes a `.NeuroStrata` folder spelled in another letter case (also in a linked worktree's main checkout), which is not a marker. Control characters in the text it prints are spelled out (`\x1b`, `\n`). A daemon that does not answer `/info` within 2 seconds counts as unknown. It starts no daemon; with no daemon it takes the store lock and holds it while it reads the store.
- `root audit` (read-only): memories whose stored paths are absolute inside the root, each with the `neurostrata_supersede_memory` call that fixes it, and paths that need a decision. `--for-root <path>` spells the corrections relative to a planned new root (relative keys of the current root included), so `root set <path>` passes after they are applied. Exits 0 when nothing is fixable, else 1. A user config that cannot be read or parsed is an error; a missing one means no project-context bindings.
- `root set`: writes the marker (in the main checkout for a linked worktree) and sets the cached root; the command writes every file itself, and a running daemon only updates the cached root (with none, the store is opened directly). Refuses a root change that would stop memories matching unless `--force` (for an unrelated new root: keys whose file exists under the old root but not the new one); refuses another namespace's marker in `<dir>` or a second marker for the namespace in the checkout unless `--replace`; binds `--source-id` only when it is unbound or bound to a missing folder.

The marker is strict JSON: `version` 1, `namespace`, and optionally `source_id` (a string, not `null`); `src/schemas/root-config.schema.json` documents it. A new marker is published with a hard link, so the filesystem must support hard links (exFAT and FAT do not). The home folder, a filesystem or drive root, and a folder outside git with a checkout below it may not hold a marker; that last check looks four levels down and skips `node_modules` and `target`.

---

## 5. SynapticMesh (Git Team Memory Sync)

Synchronizes shareable `rule`, `fact`, and `procedure` definitions across teammates over standard Git (`--ff-only` pull and push) while preserving local private sovereignty.

```bash
neurostrata-mcp synaptic-mesh init <mesh_name> [--namespace <ns>] [--remote <url>]
neurostrata-mcp synaptic-mesh join <mesh_repo_path>
neurostrata-mcp synaptic-mesh push
neurostrata-mcp synaptic-mesh pull
neurostrata-mcp synaptic-mesh status
neurostrata-mcp synaptic-mesh leave
neurostrata-mcp synaptic-mesh recover
```

---

## 6. Local Learning & Laya

### `learn`

Manages the local deduplication learning loop: datasets, candidate training, evaluation gates, promotion, and rollback.

```bash
neurostrata-mcp learn status
neurostrata-mcp learn pause
neurostrata-mcp learn resume
neurostrata-mcp learn train
neurostrata-mcp learn rollback
neurostrata-mcp learn reset
```

`learn train VERSION` normalizes `VERSION` once (leading/trailing whitespace is trimmed) and uses that same identity for the candidate artifact, evaluation report, and promoted `active_version`. A blank normalized version is refused before any candidate artifact is written, and training for whitespace-equivalent versions is serialized. Promotion requires both the evaluation report and the loaded candidate bundle to declare that exact identity. Persisted active and previous-good versions are trimmed on load, so models promoted by older runs still gate. The serving provider reports the identical manifest identity, so a promoted model leaves shadow mode and can gate bare standalone writes. Evaluation refuses reports whose candidate is missing or the default placeholder.

Dataset files are written under a version-specific directory so concurrent
trainings for different versions never overwrite shared dataset files. After a
successful promotion, the active bundle is copied into the serving location so
`learn train` output and serving readers see the identical bundle.

### `laya`

<!-- neurostrata-ouqa issue #841: laya fetch/anchor contract wording -->

Fetches a pinned, checksum-verified Laya ONNX duplicate-judgment bundle into `artifacts/laya-bundle` by default. Downloads are staged in an isolated directory and validated there load-equivalently: the staged bundle must pass the same strict `load()` checks as a served bundle (declared identity, non-empty string `embedder_id`, a parseable `tokenizer.json` for every non-stub bundle, manifest/calibration declarations and hashes, model shape, an external trust anchor pin, and a usable ONNX inference session for non-stub models) before the target symlink is atomically re-pointed at the new content directory. The external trust anchor comes from operator config (`laya_model_sha256` defaults to the compiled shipped-model pin, `laya_calibration_sha256` is required whenever a bundle carries calibration data, `laya_temperature` defaults to `1.0`, `laya_model_version` defaults to the compiled shipped version, and `laya_calibration_tier` defaults to `proxy_internal` with `gold` opt-in); the `laya` CLI reads operator config when it exists and validates against that configured anchor, falling back to the shipped anchor when no config file exists (a present but unreadable or malformed config still fails closed). `LayaOnnxProvider::fetch_model` uses the compiled-in shipped anchor, while `fetch_model_with_anchor` accepts an explicit operator anchor. Manifest-declared hashes, temperature, model identity, and calibration tier must agree with the anchor and never self-authenticate, and a Gold-tier manifest must declare `model_sha256` matching the anchor. A manifest that passes a weaker identity/`embedder_id` check but cannot actually load is rejected rather than swapped in. The fetchable set equals the load-usable set: `load()` may return `Ok` with `RuntimeState::Unavailable`/`Degraded` when no usable inference session and no calibration are available, but fetch validation rejects such a bundle rather than swapping it in. `load()` is the single strict gate for malformed declarations, while an ORT session that cannot be opened degrades to `Unavailable`/`Degraded`. Readers never see a missing bundle, a failed or invalid fetch leaves any usable installed bundle untouched, concurrent fetches cannot interleave their files, and an interrupted legacy conversion is journaled for recovery on the next fetch or load.

```bash
neurostrata-mcp laya [MODEL] [--out-dir <dir>]
```

### GLiNER (no CLI subcommand)

GLiNER entity/relation extraction runs **inside the daemon**, not as a CLI subcommand: `neurostrata_add_memory` with `extract_entities: true` runs the local ONNX GLiNER engine (`src/gliner.rs`) and stores the extracted entities as `metadata.gliner_candidates` on the memory, each marked `review_only`. There is no `neurostrata-mcp gliner` command.

---

## 7. Diagnostics, Telemetry & Backups

### `doctor`

Read-only upgrade and schema consistency audit across one or all namespaces, with every finding labeled by `[namespace]`.

```bash
neurostrata-mcp doctor [--namespace <ns>]
```

Each namespace is classified against its live generation set read before and after the row scan (bounded retries). If a concurrent ingest keeps changing the set, `doctor` skips that namespace with a warning on stderr and reports a skipped-namespace summary instead of printing transient counts; a plain listing still gets its rows. A run where every namespace was skipped classified nothing and exits non-zero (`doctor: every namespace was skipped; nothing could be classified`), so a script cannot read an empty report as a clean bill of health.

Rule targets are stored as `ns::path`, without an ingest generation, so a rule stays on its file across re-ingests and from every worktree. `doctor` counts a stored `ns::path` target as present when it resolves to that same path; on an exact-target vault row the target binds only its literal id or its own-namespace-stripped alias, never a generation node or path suffix. A namespace-qualified target never resolves by the end of its path, so one whose file is gone counts as matching nothing. A plain target on a row with exact targets (vault notes bind only the literal id) counts as resolvable when its literal or stripped spelling names a stored row. The `task_complete` precheck uses the same rule. `normalize-metadata` rewrites a generation-pinned `ns::G::path` target in `related_to`, `contained_by`, `governs`, `extracted_from` or `depends_on` to `ns::path`, as the post-ingest pass does. It leaves rows with exact targets (vault notes, including legacy rows carrying the exact marker without vault provenance) and rows imported through the mesh unchanged.

### `bus-metrics`

Queries the Thalamic Bus event dispatcher counters (`published`, `delivered`, `dropped`, `queue_depth`) over HTTP.

```bash
neurostrata-mcp bus-metrics
```

### Logging

All `tracing` output goes to **stderr**, never stdout. Stdout is the MCP stdio channel, so a log line there would corrupt the protocol; the process installs one subscriber at startup with ANSI escapes off, and a second install is a no-op. `RUST_LOG` sets the filter. When it is unset or cannot be parsed (for example `RUST_LOG=neurostrata_mcp=lolwut`), the filter falls back to `info` rather than failing startup or going silent.

On Linux and macOS, crash breadcrumbs are files, not log lines: they go to a `crash` folder beside the database ([Crash Recovery & WAL Integrity](ops/crashes.md)).

```bash
RUST_LOG=debug neurostrata-mcp status
```

### `backup` & `restore`

Creates a checkpointed snapshot (`CHECKPOINT` + store copy + `manifest.json`) or restores a snapshot into a new database path.

```bash
neurostrata-mcp backup <backup_dir> [--no-open]
neurostrata-mcp restore <backup_dir> --into <new_db_path>
```

`backup --no-open` copies the database, its write-ahead log, the checkpoint shadow, and the store-state sidecar directly to disk without opening or checkpointing the store. It **takes the store lock and holds it for the whole copy** (`#209`, `#241`): it refuses while another process holds the lock, and it fails closed when the lock cannot be taken at all, because an untakeable lock is not evidence that the store is free. Holding the lock across the window means a daemon that starts mid-copy cannot change the files being captured. Use a plain `backup <dir>` (daemon-coordinated) or `shutdown` first when the daemon is running.

`restore` likewise **takes the target's store lock before it re-checks the destination and holds it until the database, every companion (`.wal`, `.wal.checkpoint`, `.shadow`, `.pinned.tmp`, `.store-state.json`), the post-install verification open, and the namespace listing have all completed**. A concurrent daemon or CLI command therefore cannot observe a half-restored store; the lock is released only after the restored set is complete or the failed copy has been rolled back.

Each member is staged **inside a private `<parent>/.<target>.restore-<pid>-<nonce>` directory (mode 0700), created exclusively with no symlink followed** (`#212a`, `#594`). On Linux, dead leftovers bearing a `creator-pid` marker from a process that is no longer alive and containing only restore-created member/stash entries are reclaimed automatically; on non-Linux platforms another process's liveness is not probed (its pid is treated as live), so its leftovers are not reclaimed automatically, while a stage retained by this process is still reclaimed by a later sweep once it leaves the in-process live set. Any pre-existing foreign entry is left untouched as the restore selects a fresh random nonce. The nonce comes from the OS entropy source: with no entropy the restore fails closed instead of falling back to a clock/pid name an attacker could pre-plant, and a marker-less staging-shaped directory (a crash before the creator marker was written) is reclaimed only after an hour's grace. Each staged file is hashed through a held open descriptor against the verified `SnapshotChecksums` map accepted during verification; the identity compared across hashing includes the inode change time on Unix, and the installed path is re-checked after rename against the metadata captured at hash time (and the inode pinned by that descriptor, opened without following a final symlink) before syncing the parent directory. Before installing the set the restore opens a durable `commit-journal` in the stage, recording each member's identity before its rename and the rename after it. A dead stage carrying a journal is replayed before anything is unlinked: a journal that accounts for every member and whose installed entries still match is completed by discarding the superseded stashes, while anything less is rolled back by removing the members it installed and renaming the stashed companions back into empty slots. A foreign entry at a companion path keeps its stash, and the stage is retained for manual recovery.

When a dead stage holds `stash-*` entries, those are the only copy of companions moved aside before the commit: reclaim first reserves every companion destination with a no-replace hard link and only then unlinks the stash entries. If a companion destination already exists, a stash index is malformed or duplicated, or a reservation fails, every earlier reservation is undone and the stage keeps all its stashes for manual recovery. Cleanup re-validates each scanned entry by identity immediately before unlinking it and finishes with a non-recursive directory removal; any read/validation mismatch or unlink error undoes every earlier reservation. Cleanup unlinks non-stash entries before stash entries so a failing non-stash cannot strand a still-present stash reservation, and if a stash file is already gone the destination hard link is preserved in place as the sole remaining companion copy (never quarantined/deleted, never touching foreign entries, neurostrata-vun4). An entry planted after the scan is never deleted and the stage is retained instead. A stage this process retained is reclaimable by a later sweep once it is no longer live, and the restore reports the retained stage path on stderr. Rollback moves a destination into a private quarantine inside the stage and deletes it only when it still matches the installed member (compared against the inode pinned by the held descriptor, using cross-platform file-type identity), so a foreign file swapped in after installation is renamed back and preserved (#746). A stashed companion is likewise restored only into an empty slot: an occupied companion destination keeps the foreign file, and its stash plus the stage directory remain for manual recovery rather than being overwritten or deleted. The same rule governs the stashing error unwind, so a companion moved aside before a later stash move fails is neither overwritten by a foreign file nor lost with the stage directory.

### `semantic-eval`

Offline v1.19.0 release gate: runs versioned SPARQL competency contracts and a 60-query four-arm retrieval ablation against real temporary LadybugDB stores, then writes one strict JSON receipt.

```bash
neurostrata-mcp semantic-eval \
  --competency eval/semantic/competency.json \
  --retrieval eval/semantic/retrieval.json \
  --iterations 3 \
  --check
```

- **Committed receipts:** the strict per-suite results are committed at `eval/semantic/competency-receipt.json` and `eval/semantic/retrieval-receipt.json`.
- `--iterations >= 3` is required by the corrected timing contract (warmup excluded; per-query latency = median across measured iterations; arm p95 over per-query medians).
- `--check` writes the receipt and exits nonzero on any gate failure or validation/execution error (fail-closed; an error never yields an empty-result PASS). Without `--check` the receipt is written and the verdict reported but the process exits zero.
- **Strict receipt (minimum):** `schema_version`, package version, fixture ids and SHA-256 digests, `evidence_class: "synthetic_deterministic"`, `production_roi_claimed: false`, competency per-query results, all four arms' aggregate/per-query metrics and rankings, ontology-targeted Recall@5, p95 overhead, derived-storage percentage, determinism SHA-256, `gate_violations`, `not_evaluated`, and overall `verdict: "PASS" | "FAIL"`.
- **Evidence boundary:** the corpus is `synthetic_deterministic`, not owner-labeled or production. `production_roi_claimed` is `false`, and `not_evaluated` names `owner_labeled_production_roi`, `blind_agent_answer_accuracy`, `owner_labeled_corpus`, `rollback_validation`, `curation_cost`, and `real_namespace_accuracy`. No production ROI, owner-labeled-corpus, blind-agent, rollback, curation-cost, or real-namespace claim is implied.
- **Current status (honest FAIL):** the registered mixed alias+hierarchy subset yields `insufficient_ontology_subset_lift 0.042857 < 0.10`; competency queries pass 8/8; overall `verdict = "FAIL"` and both final `--check` runs exit nonzero. This is the gate failing closed, not a CLI defect. Strict receipts are complete: remediation 65/65 with zero ignored/failed, six `not_evaluated` exclusions, and identical determinism SHA-256 `5f378d7b6d2666dbaef44a06fa80de1b75f5dec2c99951559593f52db4f45583`. The 1.19.0 release record references the `--output` receipt and remediation-runner JSON; no semantic-gate PASS or production claim is made.
- **Remediation runner:** `eval/registry.json` suite `semantic-evaluation` pins the 36 named `semantic_eval_metrics_test` cases plus 17 competency and 12 ablation inline tests with `ignored: 0`. Run `EVAL_ALLOW_DIRTY=1 scripts/remediation-eval.sh semantic-evaluation` with `--json` pointed at a repo-relative path on intentionally dirty trees only; it never ignores test failures. Suite-level results are reflected in the committed `eval/semantic/competency-receipt.json` and `eval/semantic/retrieval-receipt.json`.

---

## Workflow, Documentation Gate & Ontology Commands

### `doc-gate`

Evaluates the Documentation Manifest against the live repository. Checks required files, prohibited filename substrings, and surface-diff rules.

```bash
neurostrata-mcp doc-gate [--root <path>] [--json]
```

- **Exit `0`:** All tiers pass; required files present; no prohibited substrings.
- **Exit `1`:** Manifest violation (missing required files, prohibited substrings, surface-diff failures).
- `--json`: Machine-readable report for CI integration.

#### Poisoned-lock policy

In the subsystems converted under #415 — the blob store (`src/learning/blob_store.rs`), recall
metrics (`src/recall_metrics.rs`), ingest jobs (`src/ingest_jobs.rs`), and the event bus
(`src/events/bus.rs`) — shared state is acquired through `lock_or_err` in `src/util.rs`. In those
subsystems a poisoned lock (a thread panicked while holding it) never panics the daemon and never
adopts the half-mutated payload: `Result`-returning operations fail with `LockPoisoned`, and
non-`Result` operations degrade that one operation (for example, a poisoned event-bus registry
snapshot skips one pulse while the dispatcher keeps running). Every poison emits `tracing::error!`
naming the site. This policy does not cover the daemon's other shared-state locks (for example
`src/buffer.rs`, the lexical index, and `TimeSeriesStore`), which still recover the guarded payload
via `into_inner()`; converting them is outside this policy's scope, so this page makes no guarantee for those locks (neurostrata-k02x).

The process-wide environment lock that serializes tests mutating `RUST_LOG`, `HOME`, and the
namespace/model variables is a `tokio` mutex instead: it has no poison state, so a panic while it is
held releases it for the next waiter rather than wedging the suite. The regression test in
`src/server.rs` pins that a panicked holder does not cascade into later acquisitions.

#### daemon-lock-monitor spawn guard

The daemon lock monitor task spawned during MCP proxy startup is now wrapped in
`crate::store::ladybug::in_background("daemon-lock-monitor", ...)` so CI's
`cargo-nextest` source guard `every_spawned_task_names_its_store_caller` passes
(#1051).

### `workflow`

Queries and manipulates the pluggable workflow lifecycle state machine and connector (`GitWorkflowConnector`, `ManifestWorkflowConnector`).

```bash
neurostrata-mcp workflow status [--root <path>] [--json]
neurostrata-mcp workflow connector [--root <path>] [--json]
neurostrata-mcp workflow transitions [--json]
neurostrata-mcp workflow install [--root <path>] [--json]
neurostrata-mcp workflow install-triggers [--root <path>] [--json]
```

- `status` (alias `connector`): Inspect active connector ID, captured scope (`branch`, `worktree`), state digest (`revision_id`, `dirty_state_hash`), and `changed_paths`.
- `transitions`: Print the static 8-stage, 23-edge `WORKFLOW_TABLE` transition table.
- `install` (alias `install-triggers`): Install and verify lifecycle triggers (Git `pre-push` and `pre-commit` hooks + `.NeuroStrata/workflow-triggers.json`) for the configured `WorkflowConnector`.

### `action`

Defines, validates, applies, and reverts Kinetic Action Types.

```bash
neurostrata-mcp action define <namespace> '<definition JSON>'  # strict validation, stores ActionTypeDefinition
neurostrata-mcp action validate <namespace> <action_type> [--params '<JSON>'] [--session-id <id>]
neurostrata-mcp action apply <namespace> <action_type> [--params '<JSON>'] [--session-id <id>]
neurostrata-mcp action revert <namespace> <receipt_id> [--force] [--session-id <id>]
neurostrata-mcp action log <namespace> [--limit 100]
```

The 5-stage fail-closed gate (ReBAC → Typed Parameters → Offline SPARQL ASK → TwinVarPrecondition → Post-Image SHACL) runs on `validate` and `apply`.

`--session-id` names the calling session (agent-supplied/pass-through; NeuroStrata does not authenticate it). A task with a live claim changes status only for the session holding it, as with `neurostrata_task_update`, so without it `validate` and `apply` are refused when they would change such a task's status. `revert` of a task-changing receipt stages the inverse transition as a new step on the current task row (#827): status-changing undo needs the holder session, note undo is open to every session, later notes stay, no old claim/heartbeat is restored, and stale status/history is refused with no writes. `scenario apply-action` takes the same option for compatibility; a scenario never stages or commits a task change.

### `taxonomy`

Manages SKOS domain taxonomies and invokes the SME Frontier Advisor.

```bash
neurostrata-mcp taxonomy set-thesis <thesis.json>
neurostrata-mcp taxonomy upsert-concept <concept.json>
neurostrata-mcp taxonomy tree [--concept <iri>]
neurostrata-mcp taxonomy briefing [--json]
neurostrata-mcp taxonomy compare <other_graph>
neurostrata-mcp taxonomy gaps
neurostrata-mcp taxonomy advise [--top-k 5]
neurostrata-mcp taxonomy validate-dag
```

### `ontology-catalog`

Inspects, verifies and reconciles the persistent ontology catalog (MCP `neurostrata_ontology_catalog`, daemon `POST /ontology-catalog`).

```bash
neurostrata-mcp ontology-catalog status <namespace> [--include-graphs] [--limit <n>] [--principal <p>]
neurostrata-mcp ontology-catalog verify <namespace> [--graph-iri <iri>] [--source-id <id>] [--principal <p>]
neurostrata-mcp ontology-catalog project <namespace> [--mode reconcile|rebuild] [--source all|embedded|registry|ontology_memory] [--principal <p>]
neurostrata-mcp ontology-catalog graphs <namespace> [--prefix <iri-prefix>] [--limit <n>] [--principal <p>]
```

Prints the JSON reply and exits nonzero unless `ok` is true, so a `verify` that reports drift exits 1. `status`, `verify` and `graphs` are read-only and offline-capable: they never mint a database. When a daemon holds the database lock the CLI forwards the same JSON body to `POST /ontology-catalog`.

### `migrate-taxonomy-ids`

Offline, idempotent migration for legacy tilde-escaped taxonomy thesis/concept row IDs (#468).

```bash
neurostrata-mcp migrate-taxonomy-ids [--namespace <ns>] [--dry-run]
```

Inventories active thesis/concept rows by namespace, maps legacy tilde IDs to canonical DR-2-safe IDs (`thesis_row_id`/`concept_row_id`), and atomically retires legacy rows with a CAS swap (canonical copy + legacy `superseded_by`/`migrated_to_canonical_id`). Inactive/migrated legacy rows are left readable and skipped. Reports scanned/migrated/skipped/conflicts/failed and `legacy_ids_remaining` (best-effort post-run census; `null`/unknown when the census read fails). Fail-closed dialect: the command aborts before writes only when required census/input cannot be read; after work begins it records per-item conflicts/failures and continues. It exits nonzero on hard write/runtime failures, including a runtime store read failure during the run (counted as a failure); pure data conflicts are reported on stderr/stdout for review but do not by themselves make the command exit nonzero. Report details are flattened to one line before printing (control characters and U+2028/U+2029 become spaces). Safe to re-run; `--dry-run` reports without writing. (task neurostrata-m9pc).

### `scenario`, `object-view`, `diff-tour` & `insights`

Creates and evaluates counterfactual ontology scenarios (`create`, `stage-memory`, `stage-twin`, `apply-action`, `eval`, `diff`, `plan-ontology-diff`, `commit`), polymorphic object views (`object-view`), structural diff tours (`diff-tour`), and repository architectural insights (`insights`). Additional administration commands include `set-metadata`, `normalize-metadata`, `storage`, `chat`, `metrics`, `graphql`, and `kge`.

`storage status` (no-open surface since #212) reports `wal_bytes` and `wal_age_secs` (regular files only) alongside artifact accounting, and answers "did this store ever recover?" from the store-state sidecar's `last_recovery { at, kind, wal_bytes }` history rather than from any live handle's flag; identity (`has_data`, descriptor) and health (checkpoint outcome) writes are split, and checkpoint outcomes persist to the sidecar so a fresh process reports the last real checkpoint.

```bash
neurostrata-mcp scenario create <namespace> [--scenario-id <id>] [--title <title>] [--ttl-secs <n>]
neurostrata-mcp scenario stage-memory <namespace> <scenario_id> <content> [--memory-id <id>] [--memory-type fact] [--metadata '<JSON>'] [--retire-id <id>]
neurostrata-mcp scenario stage-twin <namespace> <scenario_id> <twin_id> --variables '<JSON>' [--schema-id <id>]
neurostrata-mcp scenario apply-action <namespace> <scenario_id> <action_type> [--params '<JSON>'] [--session-id <id>]
neurostrata-mcp scenario eval <namespace> <scenario_id> '<SPARQL query>' [--format json]
neurostrata-mcp scenario diff <namespace> <scenario_id> [--compare-to <scenario_id>]
neurostrata-mcp scenario commit <namespace> <scenario_id>
neurostrata-mcp scenario plan-ontology-diff <namespace> \
  [--scenario-id <id>] [--add-turtle <ttl>] \
  [--retract-triples <ntriples>]... \
  [--candidate-shacl-turtle <ttl>] [--principal <p>]
neurostrata-mcp object-view <namespace> <id>
neurostrata-mcp diff-tour <namespace> [--range <rev_range>]
neurostrata-mcp insights <namespace>
```

### `twin`

Manages polymorphic digital twins and telemetry ingestion.

```bash
neurostrata-mcp twin create <schema.json>
neurostrata-mcp twin ingest <twin_id> <telemetry.json>
neurostrata-mcp twin state <twin_id>
neurostrata-mcp twin history <twin_id> [--limit 50]
```

### `task`

Central Executive task lifecycle commands.

```bash
neurostrata-mcp task create <namespace> --title "<title>" [--description "<desc>"] [--priority <0-3>] [--labels <labels>] [--parent <id>] [--blocked-by <id>]
neurostrata-mcp task list <namespace> [--status <open|in_progress|blocked|done>] [--ready] [--assignee <id>]
neurostrata-mcp task claim <namespace> <id>
neurostrata-mcp task update <namespace> <id> --status <open|in_progress|blocked> [--note "<note>"]
neurostrata-mcp task complete <namespace> <id> --extracted-memory <memory_id>
neurostrata-mcp task validate <namespace>
neurostrata-mcp task gate <namespace> [--strict] [--self-test] [--rev <commit> [--ref <refs/heads/branch>]]
```

### `chat`

Local-first RAG chat over project memories.

```bash
neurostrata-mcp chat ask --namespace <namespace> --question "<question>" [--top-k 5]
```

`chat ask` resolves its ReBAC principal like every local CLI fallback that dispatches a server handler (`action`, `scenario`, `object-view`, `locate`, `diff-tour`, `insights`, `graphql`, `taxonomy`): `NEUROSTRATA_STRICT_REBAC` wins (fail-closed `anonymous`), then `NEUROSTRATA_PRINCIPAL`, then the config file's `default_principal` (re-read on each call), then `anonymous`. Non-admin callers cannot delegate via a `principal` argument; admin delegation follows the shared resolver. The CLI sends no `x-neurostrata-principal` header.

---

## 8. Data Connectors & Agent Kernel

### `data-connector`

Interact with external data pools via registered DataConnectors.

```bash
neurostrata-mcp data-connector list
neurostrata-mcp data-connector describe --connector-id <connector_id> --pool-id <pool_id>
neurostrata-mcp data-connector register-pointer --namespace <namespace> --payload @pointer.json --connector-id <connector_id> --pool-id <pool_id> --pointer-id <pointer_id> --pointer-uri <uri> --entity-type <entity_type> --captured-at-secs <captured_at_secs> --max-staleness-secs <max_staleness_secs>
neurostrata-mcp data-connector resolve --namespace <namespace> --pointer-id <pointer_id> --offset <offset> --limit <limit> --max-bytes <max_bytes> --now-secs <now_secs>
neurostrata-mcp data-connector apply-effect --namespace <namespace> --pointer-id <pointer_id> --operation <operation> --payload @effect.json --action-receipt-id <action_receipt_id> --idempotency-key <idempotency_key> --expected-source-sha256 <expected_source_sha256> --now-secs <now_secs>
neurostrata-mcp data-connector mediate --namespace <namespace> --from-stage <from_stage> --to-stage <to_stage> --gate-passed <bool> --pointer-id <pointer_id> --offset <offset> --limit <limit> --max-bytes <max_bytes> --now-secs <now_secs>
```

---

## 9. Vault-LD Markdown Sync

### `vault-sync`

Bidirectional W3C YAML-LD 1.0 / Vault-LD sync between a namespace and a Markdown vault, with Open JSON Canvas 1.0 topology export. Positional arguments, in order: `action` (`export`|`import`), `namespace`, `vault_path`, `output_dir`, optional `principal`.

```bash
neurostrata-mcp vault-sync export NeuroStrata /path/to/vault /path/to/out [principal]
neurostrata-mcp vault-sync import NeuroStrata /path/to/vault /path/to/out [principal]
```

Export writes one YAML-LD Markdown note per memory readable by `principal` (ReBAC `can_read_memory`; default `default`), plus `topology.canvas` (Open JSON Canvas 1.0) under `output_dir`. Import secret-scans and SHACL-validates (`Mode::Native`) every `*.md` BEFORE any store write — violating notes are skipped and reported in `errors`, never partially stored; each stored note passes a ReBAC `can_write_memory` check. Unresolved `[[WikiLinks]]` materialize as `stub: true` notes. `vault_path`/`output_dir` resolve under the process cwd (CLI/MCP J6 boundary); the HTTP daemon instead validates against its startup root and `allowed_external_dirs`. The same behavior is available over HTTP as `POST /vault-sync`. See [`ops/obsidian.md`](ops/obsidian.md).

## Test-Only Model Environment Serialization

Tests in the CLI binary that override the process-wide `NEUROSTRATA_MODEL` variable acquire one shared `MODEL_ENV_TEST_LOCK` for the whole test. This keeps parallel tests from observing another test's override or restoring a stale value. Tests that mutate `HOME`/`USERPROFILE` (including the CLI root-registry pristine-store test) use the shared lock-free `HomeGuard`, which restores both variables on drop and asserts home resolution never reads the real user home; other env-mutating tests use RAII `EnvGuard`s under the shared poison-tolerant env lock. No CLI command or runtime behavior changes.

## Test-Only Environment Lock Recovery

Tests in the CLI binary that mutate process environment variables share a poison-tolerant lock guard, so a panicking test cannot poison later tests. Sites using an `EnvRestore` guard or explicit restore code restore prior values; sites without one can still leak an override after a panic. No CLI command or runtime behavior changes.

## Verification Note — Laya Shared Module Wiring

The `src/main.rs` change in the #746 learn residual pass only wires the neutral `mod laya;` shared contract module into the crate for the judgment and learning subsystems. No CLI command, flag, output, or runtime behavior changes; the command reference above remains authoritative.

## Verification Note — Rust Edition 2024

The `src/main.rs` change in the edition migration moves the crate to Rust edition
2024 without touching the command surface: every command, flag, default and exit
code in the command reference above is unchanged, and no output text or envelope
field moved. Only source form changed — the Windows `MoveFileExW` `extern` block is
now `unsafe extern`, environment mutations in the CLI tests are wrapped in `unsafe`,
nested `if`s are merged into `let` chains, other lint fixes are applied, and the
tree is reformatted with rustfmt's 2024 style edition.

## Test-Only CLI Binary Path Resolution

The `t4_cli_binary` test helper in `src/main.rs` checks `NEXTEST_BIN_EXE_neurostrata-mcp` and `CARGO_BIN_EXE_neurostrata-mcp` first and then resolves `<profile>/neurostrata-mcp` from either `<profile>/deps/<bin>` or Cargo's `<profile>/build/<pkg>/<hash>/out/<bin>` layout (including extracted nextest archives). No CLI command, flag, output, or runtime behavior changes; the command reference above remains authoritative.

## Verification Note — AC4 Target Classification Alignment

The diagnostic call sites in `src/main.rs` now call `classify_normalizable_namespace_targets`, matching `post_ingest_normalize::normalize_namespace_targets` so CLI diagnostics classify only declaration rows normalization is allowed to rewrite while building `KnownIds` from all rows. No CLI subcommand name or flag changed.

## Verification Note — Real-Time Mesh Forwarding & Learning Hardening

- **`synaptic-mesh up`, `join-token`, and `peers`:** Forward to the running daemon's `POST /mesh/realtime` route by default so nodes attach to the live `LadybugStore` and `ThalamicBus`; `--foreground` runs locally without forwarding, and `--nats-url` requires building with `--features nats-mesh`.
- **`learn train`, `promote`/`rollback`, and `learn reset --purge-observations`:** `learn train` honors the persisted pause state (`status.json`), uses disjoint calibration splits, refuses zero-data synthetic promotion, and mirrors the 4-file serving bundle (`model.onnx`, `manifest.json`, `calibration.json`, `tokenizer.json`) into the root cache before mutating `active_manifest.json` (both `promote` and `rollback` fail closed on copy errors without changing the manifest). Dataset builds propagate unreadable file errors and fail closed on malformed JSONL lines. `learn reset --purge-observations --confirm-purge` propagates directory deletion errors before zeroing counters or reporting success.
- **`realization_status` CLI help:** Documents the valid enum values (`unknown|unimplemented|partial|implemented|external_only`).
