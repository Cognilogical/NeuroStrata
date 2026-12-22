# Security Architecture & OWASP LLM Top-10 Hardening

> **Why you care:** Giving an AI agent persistent memory and tool access should never open a backdoor into your machine or leak secrets into an embedding store. NeuroStrata enforces defense-in-depth across network binding, path traversal, fail-closed secret rejection, query escaping, and destructive-tool isolation.

---

## 1. Defense-in-Depth Summary

| Threat Vector (OWASP LLM Top-10)     | NeuroStrata Mitigation                                                                                                                                                                                                                                                                                                    | Source Module                                        |
| :----------------------------------- | :------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | :--------------------------------------------------- |
| **Unauthorized Network Access**      | Loopback-only HTTP binding (default `127.0.0.1:34343`; configurable to `127.0.0.0/8` or `::1` via `--addr`, `NEUROSTRATA_DAEMON_ADDR`, `NEUROSTRATA_DAEMON_PORT`, or config `daemon_addr`, with non-loopback values refused) + mandatory 256-bit Bearer Token (`~/.config/neurostrata/daemon.token`, `0600` permissions). | `src/server.rs`, `src/main.rs`, `src/daemon_addr.rs` |
| **Arbitrary Path Traversal (`J6`)**  | Caller-Path Authority (`check_caller_path`) canonicalizes every path passed to `/ingest`, `/backup`, `/export-graph`, `/tasks/import`, and the root passed to `/cli/root` (`hooks install` and `root set` setting a cached root), restricting access to `startup_root` or explicit `allowed_external_dirs`.               | `src/server.rs`, `src/config.rs`                     |
| **Secret & Credential Leakage**      | A fail-closed secret scanner **rejects** the write outright when the payload contains a credential, so sensitive material never reaches a vector index, the Episodic Buffer, or a Git-shared SynapticMesh record.                                                                                                         | `src/secrets.rs`, `src/buffer.rs`                    |
| **Cypher / SPARQL Injection**        | Strict string escaping (backslashes escaped prior to quotes) and validated identifier checks across all LadybugDB Cypher and SPARQL (`spargebra` / `sparopt`) queries.                                                                                                                                                    | `src/store/ladybug.rs`, `src/rdf/sparql.rs`          |
| **Destructive Agent Hallucinations** | Zero destructive MCP tools: `delete`, `move`, and `restore` do not exist on the MCP JSON-RPC surface and can only be invoked by an operator via the CLI.                                                                                                                                                                  | `src/server.rs`, `src/main.rs`                       |
| **Unsafe Shell / Action Execution**  | Prefrontal Cortex intercepts candidate actions via `neurostrata_guard_validate`, evaluates semantic guard rules, and supports Podman-sandboxed verification with a digest-pinned image, no capabilities, bounded pids/memory, and no network.                                                                             | `src/guard/`                                         |

### 1.1 Canonical Namespace & ID Validation (DR-1 / DR-2)

Namespaces and memory ids are the store's addressing scheme, so one validator in `src/domain.rs` guards every entry point instead of each surface testing its own shape.

- **DR-1 namespaces:** 1–64 ASCII characters from `[A-Za-z0-9._-]`; only a leading `.` is banned. `:` is banned so a qualified id always splits at its first `::`. A leading `-` or `_` is a legal namespace character, so CLI-option injection (`-x`, `--help`) is prevented where a value becomes a command argument: `usable_namespace` additionally requires a leading ASCII letter or digit before a harness plugin or `task gate` ever receives it.
- **DR-2 ids:** a bare id is 1–128 ASCII characters from `[A-Za-z0-9._:-]`. A qualified id `<namespace>::<path>` validates compositely: the prefix passes DR-1, the path is non-empty, and the path contains no single quote, double quote, backslash, or control character. Spaces and `/` remain valid in the path because file-path ids need them.
- **Typed refusals:** `ValidationError::Namespace` and `ValidationError::Id` render `ERROR [NAMESPACE]: …` and `ERROR [ID]: …`, naming both the rejected value and the rule it broke.
- **Uniform enforcement:** the MCP server, `neurostrata_get_memory`, the task tools, `LadybugStore::{upsert, relocate, commit_action_batch}`, and SynapticMesh import run the same checks before any store access or write. The project root marker and harness-plugin namespace checks delegate to the same rule, and `src/schemas/root-config.schema.json` mirrors it. Qualified ids must name the namespace they address; an existing row does not excuse a foreign prefix. Legacy colon-bearing root-marker namespaces and bare file-path ids remain readable and updatable, but caller-supplied namespaces are strictly validated before catalog access and new writes use the strict shapes.

---

## 2. Loopback Daemon & Bearer Token Authentication

When running in HTTP daemon mode, `neurostrata-mcp` binds exclusively to a numeric loopback address (`127.0.0.0/8` or `::1`; default `127.0.0.1:34343`). The daemon and its first-party clients resolve one address through the shared resolver (`--addr` > `NEUROSTRATA_DAEMON_ADDR` > `NEUROSTRATA_DAEMON_PORT` > config `daemon_addr` > default); `localhost` and non-loopback values are refused with a named `loopback-only` error at the daemon, CLI, and MCP proxy, so binding beyond loopback is not possible through this setting. Two isolated instances can coexist on different loopback ports with separate stores and config (see the two-instance recipe in the [CLI Reference](../cli-reference.md)). On startup, it generates or loads a high-entropy bearer token at `~/.config/neurostrata/daemon.token` with strict `0600` file permissions. Every mutating or read endpoint (`/mcp`, `/ingest`, `/backup`, `/export-graph`, `/tasks/import`, `/bus/metrics`) verifies the `Authorization: Bearer <token>` header.

---

## 3. Caller-Path Authority (`J6`)

Because multiple workspaces can share a single user-level daemon, NeuroStrata enforces strict path boundaries via `check_caller_path`:

- Every caller-supplied filesystem path is resolved to its canonical absolute path (`std::fs::canonicalize`), defeating `..` traversal and symlink escapes.
- The canonical path must reside inside the daemon's `startup_root` or an explicit directory listed in `allowed_external_dirs` within `~/.config/neurostrata/config.json`.
- Any path outside those boundaries is rejected before touching the filesystem.

---

## 4. Automatic Secret Rejection (Fail-Closed)

Before any memory node is embedded into LadybugDB or appended to the rolling Episodic Buffer (`.NeuroStrata/sessions/current.md`), NeuroStrata runs the payload through a fail-closed secret scanner (`src/secrets.rs`). The scanner compiles its regexes once, and **rejects the write outright** — it does not redact and does not silently drop the secret. There is no `[REDACTED]` substitution anywhere in the codebase.

The scanner recognizes:

- **Provider token forms** — `sk-ant-*`, `sk-*`, `sk-proj-*`, `ghp_` / `gho_` / `ghs_` / `ghr_` / `github_pat_*`, `xoxb-` / `xoxp-` / `xoxr-` / `xoxs-`, `AKIA*` — validated against per-provider length and character-class rules rather than a bare prefix match.
- **Key/value credentials** — `api_key`, `apikey`, `secret`, `token`, `password`, `passwd`, `private_key`, `client_secret`, `access_token`, `refresh_token`, `bearer` assigned a value.
- **JWTs** — three base64url segments separated by dots.
- **High-entropy assignments** — secret-like keys whose value is a long opaque token with no whitespace or path separators.

Rejection categories are `provider_token`, `jwt`, `password`, `high_entropy_secret`, `oversized_input`, and `max_depth_exceeded`; each rejection names the offending location (for example `add_memory.content` or `add_memory.metadata.governs`). The scanner is invoked at the write entry points `neurostrata_add_memory`, `neurostrata_supersede_memory`, `neurostrata_append_log`, `neurostrata_task_complete`, mesh import, and ingest dry-run. (`neurostrata-mcp edit` — the operator-side CLI edit — scans the same way.)

---

## 5. Non-Destructive MCP Surface & Bi-Temporal Auditability

Autonomous agents can create, search, relate, and supersede memories (`neurostrata_add_memory`, `neurostrata_supersede_memory`, `neurostrata_archive_memory`), which preserve full historical provenance via `valid_from` and `valid_to` timestamps. Permanent row deletion (`neurostrata-mcp delete`) is physically omitted from the MCP server schema so a prompt-injected or hallucinating agent cannot wipe project knowledge.

---

## 6. Guard Sandbox Execution Hardening (issue #410)

When `use_sandbox: true` evaluates a `bash` or `script` action, the payload runs in an ephemeral Podman container whose image is **pinned by digest**, not by tag:

```
alpine@sha256:bc21487101ae47172509130ee1092cc273a831968d64b617776d1f69c81e42ab
```

The digest is the multi-arch `alpine:3.21` OCI index, resolved on 2026-11-25 from the Docker Hub registry (`Docker-Content-Digest` on the manifest `HEAD` for `library/alpine:3.21`) and cross-checked against `podman pull alpine:3.21`'s `RepoDigests` (via `podman inspect`). A tag such as `alpine:3.21` can be re-pushed, which would silently change the code the guard executes; the digest cannot.

Every run pins this hardening set in `sandbox_run_args` (`src/guard/sandbox.rs`):

| Flag                      | Effect                                                      |
| :------------------------ | :---------------------------------------------------------- |
| `--rm`                    | The container is discarded after the verdict.               |
| `--cap-drop=ALL`          | No Linux capabilities.                                      |
| `--pids-limit=256`        | Bounds fork bombs.                                          |
| `--memory=512m`           | Bounds memory use.                                          |
| `--network=none`          | No network access.                                          |
| `--read-only`             | Container root filesystem is read-only.                     |
| `-v <cwd>:/workspace:ro`  | The project is mounted read-only.                           |
| `--tmpfs=/tmp:size=64m`   | Bounded in-memory scratch space; nothing persists.          |
| `-w=/workspace` + `sh -s` | The payload is streamed over stdin, never passed in `argv`. |

The working directory is refused (`working_directory_refusal`) when it is `/` or sits under `/etc`, `/home`, `/var/run`, `/run`, `/private/var/run`, `/root`, `/sys`, `/dev`, `/proc`, or `/boot` -- the canonical spellings are listed alongside `/var/run` because `evaluate` canonicalizes the directory first (on Linux `/var/run` resolves to `/run`). The check compares whole path components, so `/etcetera` and `/homework` are ordinary project directories while `/etc/passwd` and `/home/user/project` are refused. The current user's home directory itself, any ancestor of it, and sensitive directories under it (`.ssh`, `.aws`, `.gnupg`, `.kube`, `.docker`, `.config`, `.password-store`, `.local/share/keyrings`, `Library/Keychains`, `Library/Application Support`) are refused as well. The refusal applies only to the sandboxed `bash`/`script` action types; other action types mount nothing and are not rejected by it. Every run is named (`--name neurostrata-sandbox-<uuid>`), and a timed-out run is killed **and reaped** (`start_kill` followed by a bounded `wait`), then removed by name (`podman rm -f --ignore`, itself bounded and killed/reaped if that cleanup subprocess exceeds its own deadline), before the guard returns `SandboxReject`. If that removal also fails, the container name is parked in a process-local quarantine registry: the next launch re-attempts the bounded removal and refuses to run beside a container that will not clear, and the first launch after a restart rediscovers containers a prior process left behind. A live container can therefore remain after the verdict, but never beside a new run. At most eight sandboxed runs execute process-wide; additional requests queue on a semaphore rather than exhausting host memory and pids. The mount path is canonicalized at request entry and re-canonicalized and rechecked against the refusal list and the workspace allowlist (`allowed_external_dirs`) immediately before `podman run`; a target that changed or was revoked in between is rejected. This narrows the check-to-mount race but cannot eliminate it in user space: the kernel resolves the bind mount after the guard's check, so a process with write access to a parent directory could still swap a path component in that window. Closing it fully requires mounting from a pinned directory handle (`openat`/`O_PATH`), which the `podman run` CLI cannot express; that residual OS-level TOCTOU is accepted here and bounded by the read-only mount and capability/pid/memory limits.

**Digest owner and cadence:** the maintainer responsible for repository security owns the sandbox digest; until a security maintainer is formally designated, that is the repository owner. They re-resolve and bump it at least monthly and immediately whenever a security advisory affects the image or its base packages — never on a schedule-driven tag update alone. A bump updates `SANDBOX_IMAGE_DIGEST` and `SANDBOX_IMAGE` together, runs the `guard-sandbox-hardening` eval suite and the guard tests, then records the verification date and registry source here. Treat an unexpected digest change as an incident, since it means the registry's content moved.
