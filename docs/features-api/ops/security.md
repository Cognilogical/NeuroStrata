# Security Architecture & OWASP LLM Top-10 Hardening

> **Why you care:** Giving an AI agent persistent memory and tool access should never open a backdoor into your machine or leak secrets into an embedding store. NeuroStrata enforces defense-in-depth across network binding, path traversal, fail-closed secret rejection, query escaping, and destructive-tool isolation.

---

## 1. Defense-in-Depth Summary

| Threat Vector (OWASP LLM Top-10)                   | NeuroStrata Mitigation                                                                                                                                                                                                                                                                                      | Source Module                                                      |
| :------------------------------------------------- | :---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | :----------------------------------------------------------------- |
| **Unauthorized Network Access**                    | Loopback-only HTTP binding (`127.0.0.1:34343`) + mandatory 256-bit Bearer Token (`~/.config/neurostrata/daemon.token`, `0600` permissions).                                                                                                                                                                 | `src/server.rs`, `src/main.rs`                                     |
| **Arbitrary Path Traversal (`J6`)**                | Caller-Path Authority (`check_caller_path`) canonicalizes every path passed to `/ingest`, `/backup`, `/export-graph`, `/tasks/import`, and the root passed to `/cli/root` (`hooks install` and `root set` setting a cached root), restricting access to `startup_root` or explicit `allowed_external_dirs`. | `src/server.rs`, `src/config.rs`                                   |
| **Secret & Credential Leakage**                    | A fail-closed secret scanner **rejects** the write outright when the payload contains a credential, so sensitive material never reaches a vector index, the Episodic Buffer, or a Git-shared SynapticMesh record.                                                                                           | `src/secrets.rs`, `src/buffer.rs`                                  |
| **Cypher / SPARQL Injection**                      | Strict string escaping (backslashes escaped prior to quotes) and validated identifier checks across all LadybugDB Cypher and SPARQL (`spargebra` / `sparopt`) queries.                                                                                                                                      | `src/store/ladybug.rs`, `src/rdf/sparql.rs`                        |
| **Destructive Agent Hallucinations**               | Zero destructive MCP tools: `delete`, `move`, and `restore` do not exist on the MCP JSON-RPC surface and can only be invoked by an operator via the CLI.                                                                                                                                                    | `src/server.rs`, `src/main.rs`                                     |
| **Unsafe Shell / Action Execution**                | Prefrontal Cortex intercepts candidate actions via `neurostrata_guard_validate`, evaluates semantic guard rules, and supports Podman-sandboxed verification with a digest-pinned image, no capabilities, bounded pids/memory, and no network.                                                               | `src/guard/`                                                       |
| **Webview Code Injection / Unbounded URL Opening** | A strict five-directive Content Security Policy plus a single, scoped `shell:allow-open` capability covering only web (`http(s)://`) links.                                                                                                                                                                 | `src-tauri/tauri.conf.json`, `src-tauri/capabilities/default.json` |

### 1.1 Canonical Namespace & ID Validation (DR-1 / DR-2)

Namespaces and memory ids are the store's addressing scheme, so one validator in `src/domain.rs` guards every entry point instead of each surface testing its own shape.

- **DR-1 namespaces:** 1–64 ASCII characters from `[A-Za-z0-9._-]`; only a leading `.` is banned. `:` is banned so a qualified id always splits at its first `::`. A leading `-` or `_` is a legal namespace character, so CLI-option injection (`-x`, `--help`) is prevented where a value becomes a command argument: `usable_namespace` additionally requires a leading ASCII letter or digit before a harness plugin or `task gate` ever receives it.
- **DR-2 ids:** a bare id is 1–128 ASCII characters from `[A-Za-z0-9._:-]`. A qualified id `<namespace>::<path>` validates compositely: the prefix passes DR-1, the path is non-empty, and the path contains no single quote, double quote, backslash, or control character. Spaces and `/` remain valid in the path because file-path ids need them.
- **Typed refusals:** `ValidationError::Namespace` and `ValidationError::Id` render `ERROR [NAMESPACE]: …` and `ERROR [ID]: …`, naming both the rejected value and the rule it broke.
- **Uniform enforcement:** the MCP server, `neurostrata_get_memory`, the task tools, `LadybugStore::{upsert, relocate, commit_action_batch}`, and SynapticMesh import run the same checks before any store access or write. The project root marker and harness-plugin namespace checks delegate to the same rule, and `src/schemas/root-config.schema.json` mirrors it. Qualified ids must name the namespace they address; an existing row does not excuse a foreign prefix. Legacy colon-bearing root-marker namespaces and bare file-path ids remain readable and updatable, but caller-supplied namespaces are strictly validated before catalog access and new writes use the strict shapes.

---

## 2. Loopback Daemon & Bearer Token Authentication

When running in HTTP daemon mode, `neurostrata-mcp` binds exclusively to `127.0.0.1` (default port `34343`). On startup, it generates or loads a high-entropy bearer token at `~/.config/neurostrata/daemon.token` with strict `0600` file permissions. Every mutating or read endpoint (`/mcp`, `/ingest`, `/backup`, `/export-graph`, `/tasks/import`, `/bus/metrics`) verifies the `Authorization: Bearer <token>` header.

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

## 6. Webview Content Security Policy & Shell Open Capability (`#413`)

The Tauri desktop shell renders graph content that originates from ingested repositories and agent-written memories. Such content is untrusted input, so the webview runs under a strict, closed policy rather than Tauri's permissive default (`csp: null`).

### 6.1 Shipped CSP

`src-tauri/tauri.conf.json` pins exactly the five directives required by issue #413 — no extra directive and no extra connection origin:

```text
default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; connect-src 'self' http://127.0.0.1:34343
```

- `default-src 'self'` and `script-src 'self'` deny remote and inline scripts in the shipped build, so injected memory text cannot execute as code.
- `style-src 'self' 'unsafe-inline'` is the single retained relaxation: the bundled UI applies computed inline styles (graph highlighting and layout), which do not execute script.
- `img-src 'self' data:` permits bundled art and inline `data:` images while rejecting remote image beacons.
- `connect-src 'self' http://127.0.0.1:34343` allows exactly same-origin requests and the loopback daemon; no remote host is reachable from the webview.

`tests/tauri_config_shape.rs` pins the policy byte-for-byte (including the exact directive count and `connect-src` token set), so a future edit that widens the CSP fails CI instead of silently shipping.

### 6.2 Scoped `shell:allow-open`

`src-tauri/capabilities/default.json` declares exactly one `shell:allow-open` permission, scoped to:

```json
[{ "url": "^neurostrata-editor://.*" }, { "url": "^https?://.*" }]
```

The allowlist covers web links plus the reserved NeuroStrata-native editor deep-link scheme. `UIPanel` emits `neurostrata-editor://file/<percent-encoded absolute path>?profile=<primary|alternate>` for file-backed nodes; the scheme is an internal envelope, not a dependency on an OS-registered handler. `open_external` decodes the path, canonicalizes it, and refuses any target outside the operator's saved project root before launching. Each path segment is percent-encoded, so `?`, `#`, and `@` in a real filename stay path data. The launcher is the command named in `NEUROSTRATA_EDITOR_PRIMARY` or `NEUROSTRATA_EDITOR_ALTERNATE`, falling back to the OS file opener, so an ordinary installation works without extra registration. No editor executable or branded scheme is named in the app. The previously duplicated bare `"shell:allow-open"` entry and the `^file://.*` and `^/.*` local-launch patterns are removed: they turned the opener into an arbitrary local-file or executable launcher. `src-tauri/gen/schemas/capabilities.json` mirrors this capability and is kept in sync.

`plugins.shell.open` is `false` in `src-tauri/tauri.conf.json`: external URLs go through `open_external`, which validates every target through `src/tauri_url_policy.rs` before handing it to the OS. The policy admits only HTTP(S) URLs with an explicit host and validated native editor paths; uppercase schemes, embedded credentials, backslashes, control characters, dot segments and encoded traversal are rejected. `tests/tauri_url_policy.rs` exercises those cases behaviorally — a stale constant in `open_external` cannot make the test pass. `tests/tauri_config_shape.rs` pins the `plugins.shell.open` key to `false` (absence would be read as `true` by tauri-plugin-shell).

### 6.3 Port override and dev-mode caveats

- **`NEUROSTRATA_DAEMON_PORT`:** the webview `connect-src` pins the default daemon origin for frontend-originated requests only. Desktop commands (`invoke`) execute in Rust and reach the daemon through `reqwest`; the webview CSP does not govern those backend requests. A supported non-default port therefore works without changing the CSP or loosening it — no need to abandon the override. If a future frontend feature calls a daemon origin directly, update the CSP and `tests/tauri_config_shape.rs` together.
- **Form submissions:** `form-action` has no `default-src` fallback, so a renderer that can submit a crafted form would otherwise reach a remote endpoint even with loopback-only `connect-src`. A navigation guard registered on the Tauri app (`url_policy::is_allowed_navigation`) confines navigations and form targets to the app origin, the loopback daemon, and — in debug builds only — the Vite dev origin. This is a behavior-level barrier: the shipped CSP stays at exactly the five issue-#413 directives, and offsite exfiltration is blocked without adding a sixth one.
- **Desktop IPC:** Tauri's webview IPC script tries its custom-protocol transport first and, when the CSP rejects that origin, falls back to `window.ipc.postMessage`, which is not a network request and is not governed by `connect-src`. The exact five-directive CSP therefore does not disable `invoke`: graph loading and other commands keep working. Adding `ipc:` or `http://ipc.localhost` to `connect-src` is unnecessary and would violate the byte-exact policy pinned by the config-shape test.

## 7. Guard Sandbox Execution Hardening (issue #410)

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
