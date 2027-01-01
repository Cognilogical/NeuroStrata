use crate::config::{DedupProviderMode, DeduplicationConfig};
use crate::diagnostic::classify::read_rows_with_optional_pin;
use crate::events::{
    EpisodicPointerEcho, EventOutbox, ExportFreshnessDirty, GuardEventLog, OutboxConfig,
    ThalamicBus,
};
use crate::judgment::DeduplicationChecker;
use crate::traits::{Embedder, VectorStore};
use axum::{
    extract::{Query, State},
    routing::{get, post},
    Json, Router,
};
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::sync::oneshot;

/// The daemon's token directory. `NEUROSTRATA_TOKEN_DIR` overrides it for
/// operators and tests alike; under `cargo test` an unset variable yields a
/// process-scoped temp directory, so a test binary never reads, creates, or
/// deletes the operator's real `~/.config/neurostrata/daemon.token`.
fn token_config_dir() -> PathBuf {
    // The per-thread test override must win over the process-wide env var:
    // otherwise a developer shell (or CI) that exports NEUROSTRATA_TOKEN_DIR
    // silently defeats the isolation that tests relying on it assume.
    #[cfg(test)]
    {
        if let Some(dir) = TEST_TOKEN_DIR_OVERRIDE.with(|dir| dir.borrow().clone()) {
            return dir;
        }
    }
    if let Ok(val) = std::env::var("NEUROSTRATA_TOKEN_DIR") {
        if !val.trim().is_empty() {
            return PathBuf::from(val);
        }
    }
    #[cfg(test)]
    {
        TEST_TOKEN_DIR
            .get_or_init(|| {
                std::env::temp_dir().join(format!("neurostrata-test-token-{}", std::process::id()))
            })
            .clone()
    }
    #[cfg(not(test))]
    {
        let home = crate::util::home_dir().unwrap_or_else(|| PathBuf::from("/tmp"));
        home.join(".config").join("neurostrata")
    }
}

/// The daemon token file's full path. One source of truth for the daemon and
/// for the server proxy tests, so an isolated token dir is honored by both.
pub(crate) fn token_path() -> PathBuf {
    token_config_dir().join("daemon.token")
}

/// The operator token file's full path (DR-5): the second credential the
/// destructive routes require, and the secret the session-attestation subkey
/// is derived from (#766). One source of truth for the daemon and the tests
/// that read or replace it.
pub(crate) fn operator_token_path() -> PathBuf {
    token_config_dir().join("operator.token")
}

#[cfg(test)]
static TEST_TOKEN_DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

// A per-thread token directory for tests that must make a credential
// deliberately unusable (a directory at the token path, an empty file).
// Mutating the process-wide test token dir for that would race every other
// test in the binary that mints or verifies an attestation; the override
// confines the damage to the calling thread and is cleared on return.
#[cfg(test)]
thread_local! {
    static TEST_TOKEN_DIR_OVERRIDE: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

/// Run `f` with this thread's token directory pointed at a fresh temp dir.
/// Nothing outside the thread sees it, and the directory is removed (and the
/// override cleared) on return, including on panic. Sync tests only: the
/// override lives on the thread that sets it.
#[cfg(test)]
pub(crate) fn with_isolated_token_dir<T>(f: impl FnOnce(&Path) -> T) -> T {
    struct Restore(PathBuf);
    impl Drop for Restore {
        fn drop(&mut self) {
            TEST_TOKEN_DIR_OVERRIDE.with(|dir| *dir.borrow_mut() = None);
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let dir = std::env::temp_dir().join(format!(
        "neurostrata-test-token-isolated-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).expect("create isolated token dir");
    TEST_TOKEN_DIR_OVERRIDE.with(|slot| *slot.borrow_mut() = Some(dir.clone()));
    let _restore = Restore(dir.clone());
    f(&dir)
}

/// A fresh token: two v4 UUIDs' raw bytes, hex-encoded (64 chars) --
/// ~244 bits of CSPRNG entropy (122 per UUID after the version and
/// variant bits). uuid draws v4 randomness from the operating system's
/// RNG (getrandom). Never a clock, a counter, or a hash of anything
/// guessable.
fn generate_token() -> String {
    let mut bytes = Vec::with_capacity(32);
    bytes.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
    bytes.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Load a token file, or create it holding a fresh token at mode 0600.
///
/// Lockout recovery (the documented path): stop the daemon, delete
/// `daemon.token` and `operator.token` from this directory, restart --
/// both are regenerated, and the operator reads the new values from the
/// files. No token value is ever logged or returned by any route.
/// Tighten an existing token file to 0600 when it is looser. Token
/// files predate the atomic-0600 creation below in some installs; a
/// group- or world-readable token hands the credential to exactly the
/// readers the file exists to exclude.
#[cfg(unix)]
fn tighten_token_permissions(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(metadata) = std::fs::metadata(path) {
        if metadata.permissions().mode() & 0o077 != 0 {
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
                .inspect_err(|e| {
                    tracing::warn!(
                        "failed to tighten token file permissions on {}: {e}",
                        path.display()
                    );
                });
        }
    }
}

fn load_or_create_token_file(path: &Path) -> String {
    if let Ok(existing) = std::fs::read_to_string(path) {
        let trimmed = existing.trim().to_string();
        if !trimmed.is_empty() {
            #[cfg(unix)]
            tighten_token_permissions(path);
            return trimmed;
        }
    }
    let token = generate_token();
    if let Some(dir) = path.parent() {
        if let Err(e) = std::fs::create_dir_all(dir) {
            tracing::warn!(
                "failed to create token file directory {}: {e}",
                dir.display()
            );
        }
    }
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        // Mode 0600 at creation, atomically: the file never exists at a
        // looser mode, not even for the write-then-chmod window.
        let created = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)
            .and_then(|mut f| f.write_all(token.as_bytes()));
        if created.is_err() {
            if let Err(e) = std::fs::write(path, &token) {
                tracing::warn!("failed to write token file {}: {e}", path.display());
            }
            tighten_token_permissions(path);
        }
    }
    #[cfg(not(unix))]
    {
        if let Err(e) = std::fs::write(path, &token) {
            tracing::warn!("failed to write token file {}: {e}", path.display());
        }
    }
    token
}

/// Load or create the per-user daemon bearer <redacted> Stored at
/// `~/.config/neurostrata/daemon.token` with mode 0600.
pub(crate) fn load_or_create_daemon_token() -> String {
    load_or_create_token_file(&token_path())
}

/// Load or create the daemon's operator token (DR-5): the second token
/// file, required in addition to the bearer on the destructive routes
/// (/delete, /shutdown, /backup). Stored at
/// `~/.config/neurostrata/operator.token` with mode 0600.
///
/// What the split does and does not do: it retires the
/// leaked-single-credential case -- a leaked bearer alone cannot delete,
/// shut down, or back up -- and nothing more. Any process running as
/// the operator's UID can read both files, so against a local attacker
/// the operator token is a second file, not a second factor. Same-UID
/// local processes remain trusted by design (loopback architecture).
pub(crate) fn load_or_create_operator_token() -> String {
    load_or_create_token_file(&operator_token_path())
}

/// Read the operator token without creating it. The session-attestation
/// verify path must use this: creating a fresh secret during verification
/// could never reproduce an existing MAC and would silently retry forever,
/// whereas a missing/empty/unreadable file must simply fail closed (#766).
pub(crate) fn read_operator_token() -> Option<String> {
    read_token_file("operator.token")
}

/// Read a token file's contents for a client: the trimmed value, or None
/// when no usable token is there. Creation is the daemon's job; clients
/// only read.
pub(crate) fn read_token_file(name: &str) -> Option<String> {
    match std::fs::read_to_string(token_config_dir().join(name)) {
        Ok(content) => {
            let trimmed = content.trim().to_string();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed)
            }
        }
        Err(e) => {
            if e.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!("failed to read daemon token file {}: {e}", name);
            }
            None
        }
    }
}

/// The one lock serializing every test in this crate that creates,
/// reads, rewrites, or deletes the real credential files
/// (`daemon.token` / `operator.token` in the token config dir): the
/// server proxy tests replace the file with fixture tokens, and the
/// daemon tests spawn daemons that load-or-create it and reread it to
/// authorize shutdown. Those spans share one path on disk but no
/// funnel, so without a common lock a local parallel run can hand a
/// spawning or stopping daemon a fixture (or absent) token and hang
/// its shutdown on a 401. CI runs the suite with --test-threads=1;
/// this lock keeps local parallel runs deterministic too. It lives
/// here because this module owns the token files; exactly one lock
/// object exists for the whole test binary.
#[cfg(test)]
pub(crate) static CREDENTIAL_FILE_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Acquire the credential-file test lock (see
/// `CREDENTIAL_FILE_TEST_LOCK`). Poisoning is recovered: the holders
/// restore shared state on drop (the server guard rewrites the real
/// token file; a daemon holder's task is awaited before the guard
/// drops), so one test's panic cannot cascade into every other
/// credential test.
#[cfg(test)]
pub(crate) fn credential_file_test_lock() -> std::sync::MutexGuard<'static, ()> {
    CREDENTIAL_FILE_TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// `std::env` is process-global, so tests that mutate or depend on
/// `NEUROSTRATA_PROJECT_ROOT` (`PROJECT_ROOT_ENV`) across modules must share a
/// single lock. Reuse the rebac lock so principal/config env tests cannot race.
#[cfg(test)]
pub(crate) use crate::rebac::ENV_LOCK;

#[cfg(test)]
pub(crate) fn project_root_env_test_lock() -> std::sync::MutexGuard<'static, ()> {
    ENV_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
pub(crate) fn project_root_env_test_lock_blocking() -> std::sync::MutexGuard<'static, ()> {
    ENV_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Constant-time equality for credential comparison: a wrong token must
/// not leak how much of it was right through response timing.
fn token_eq(provided: &str, expected: &str) -> bool {
    let a = provided.as_bytes();
    let b = expected.as_bytes();
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for i in 0..a.len() {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

/// Whether a Host or Origin authority names this machine: `127.0.0.1`,
/// `localhost`, or `[::1]`, with any port (or none). An absent Host is
/// not passed here at all (the middleware skips the check): hyper
/// rejects Host-less HTTP/1.1 before routing, and the *hostname* --
/// never the port -- is the rebinding defense.
fn is_loopback_host(value: &str) -> bool {
    let host = if let Some(rest) = value.strip_prefix('[') {
        rest.split(']').next().unwrap_or(rest)
    } else if value == "::1" {
        "::1"
    } else {
        value.split(':').next().unwrap_or(value)
    };
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// Whether an `Origin` header value names this machine. Only a loopback
/// authority passes: an Origin without a scheme/authority separator (e.g.
/// `null`) and any non-loopback authority are refused. The scheme itself is
/// not checked -- the rebinding defense is the hostname, same as Host.
fn is_allowed_origin(origin: &str) -> bool {
    let authority = origin.split("://").nth(1).unwrap_or(origin);
    is_loopback_host(authority)
}

fn forbidden(body: &'static str) -> axum::response::Response {
    axum::response::Response::builder()
        .status(axum::http::StatusCode::FORBIDDEN)
        .body(axum::body::Body::from(body))
        .unwrap()
}

fn unauthorized() -> axum::response::Response {
    axum::response::Response::builder()
        .status(axum::http::StatusCode::UNAUTHORIZED)
        .body(axum::body::Body::from(
            "unauthorized -- the daemon requires the bearer token from daemon.token \
             in its config directory; if you are locked out, stop the daemon, delete \
             daemon.token and operator.token there, and restart (they are regenerated)",
        ))
        .unwrap()
}

/// Tags store work done by an HTTP route with the route's pattern, so a held
/// store turn names the route that holds it. The raw path stays out: the tag
/// is shown to other callers, and a path may carry ids. /mcp re-tags per tool.
async fn store_caller_middleware(
    req: axum::http::Request<axum::body::Body>,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let route = req.extensions().get::<axum::extract::MatchedPath>();
    let tag = format!("http:{}", route.map_or("(no route)", |r| r.as_str()));
    crate::store::ladybug::with_store_caller(tag, None, next.run(req)).await
}

pub(crate) mod checkpoint_notes;

#[cfg(test)]
mod store_caller_middleware_tests {
    use tower::ServiceExt;

    #[tokio::test]
    async fn a_routed_request_is_tagged_with_its_route_pattern() {
        let app = axum::Router::new()
            .route(
                "/probe/{id}",
                axum::routing::get(|| async {
                    crate::store::ladybug::current_store_caller()
                        .map_or_else(|| "untagged".to_string(), |c| c.full())
                }),
            )
            .layer(axum::middleware::from_fn(super::store_caller_middleware));
        let response = app
            .oneshot(
                axum::http::Request::get("/probe/7")
                    .body(axum::body::Body::empty())
                    .expect("a request"),
            )
            .await
            .expect("a response");
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("a body");
        assert_eq!(String::from_utf8_lossy(&body), "http:/probe/{id}");
    }
}

/// Axum middleware that decides whether a caller may use the daemon at
/// all -- the one place caller trust is decided (Task 1). Rules, in
/// order:
/// 1. The `Host` header must name loopback -- otherwise **403**. A
///    DNS-rebinding page makes the browser send the attacker's hostname
///    here; a local tool never does.
/// 2. An `Origin` header, when present, must name loopback -- otherwise
///    **403**. Browsers send Origin on cross-origin POSTs; a local tool
///    that sends one sends its own loopback origin.
/// 3. Every route except `/health` requires `Authorization: Bearer
///    <daemon token>` -- missing or wrong is **401**.
/// 4. The destructive routes (/delete, /shutdown, /backup) additionally
///    require the operator token in `X-NeuroStrata-Operator` -- missing
///    or wrong is **403**.
///
/// The threat split (DR-5): the tokens are a browser/DNS-rebinding
/// defense plus single-credential leak containment; same-UID local
/// processes remain trusted by design (loopback architecture).
async fn auth_middleware(
    State(state): State<AppState>,
    req: axum::http::Request<axum::body::Body>,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let headers = req.headers();

    // Rules 1-2 bind every route, /health included: a rebinding page is
    // refused before any handler runs. A header that is not valid UTF-8 is
    // treated as a foreign host/origin, never silently skipped.
    if let Some(raw_host) = headers.get(axum::http::header::HOST) {
        match raw_host.to_str() {
            Ok(host) => {
                if !is_loopback_host(host) {
                    return forbidden("forbidden -- Host must name loopback");
                }
            }
            Err(_) => return forbidden("forbidden -- Host must name loopback"),
        }
    }
    if let Some(raw_origin) = headers.get(axum::http::header::ORIGIN) {
        match raw_origin.to_str() {
            Ok(origin) => {
                if !is_allowed_origin(origin) {
                    return forbidden("forbidden -- Origin must name loopback");
                }
            }
            Err(_) => return forbidden("forbidden -- Origin must name loopback"),
        }
    }

    // /health is unauthenticated so liveness probes work.
    if req.uri().path() == "/health" {
        return next.run(req).await;
    }

    let provided = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));
    match provided {
        Some(tok) if token_eq(tok, &state.daemon_token) => {}
        _ => return unauthorized(),
    }

    if matches!(req.uri().path(), "/delete" | "/shutdown" | "/backup") {
        let operator = headers
            .get("x-neurostrata-operator")
            .and_then(|v| v.to_str().ok());
        match operator {
            Some(tok) if token_eq(tok, &state.operator_token) => {}
            _ => {
                return forbidden(
                    "forbidden -- this route also requires the operator token \
                     (X-NeuroStrata-Operator; see operator.token in the config directory)",
                );
            }
        }
    }

    // The label is built lazily: `begin_lazy` invokes the closure only
    // when profiling is enabled, so the disabled fast path allocates
    // nothing here. The guard is still created for every authenticated
    // non-/mcp request, exactly as before.
    let _memory_guard = (req.uri().path() != "/mcp").then(|| {
        crate::procmem::CallGuard::begin_lazy(|| format!("http:{}", req.uri().path()), None)
    });
    if crate::rebac::current_authenticated_principal() == "admin" {
        AUTHENTICATED_ADMIN_TRANSPORT.scope((), next.run(req)).await
    } else {
        next.run(req).await
    }
}

/// How often the daemon flushes to durable storage. Anything written between
/// checkpoints is lost if the process is killed, so this bounds the damage.
const CHECKPOINT_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

/// Who this daemon is: the build it was STARTED from. The fingerprint is
/// captured once at startup because the file on disk can be replaced under a
/// running process -- the guinea pig re-verified a shipped fix through a
/// pre-fix daemon and filed a false "still open" (round 3, BUG-10 follow-up).
#[derive(Clone, serde::Serialize)]
pub(crate) struct BuildInfo {
    version: &'static str,
    exe_hash: u64,
    exe_len: u64,
    pid: u32,
    started_at: i64,
}

/// FNV-1a over the current executable, plus its length. Hand-rolled arithmetic
/// stays stable across builds and toolchains where std's hasher does not, and
/// the comparison is daemon-startup-time versus the binary on disk now.
pub(crate) fn exe_fingerprint() -> (u64, u64) {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut len = 0u64;
    if let Ok(path) = std::env::current_exe() {
        if let Ok(bytes) = std::fs::read(&path) {
            len = bytes.len() as u64;
            for b in bytes {
                hash ^= b as u64;
                hash = hash.wrapping_mul(0x0100_0000_01b3);
            }
        }
    }
    (hash, len)
}

#[derive(Clone)]
struct AppState {
    embedder: Arc<dyn Embedder>,
    vector_store: Arc<dyn VectorStore>,
    /// The thalamic bus. In the state so every request handler can emit the
    /// pulses its storage mutations produce; `POST /bus/metrics` reports it.
    /// Constructed before the HTTP server binds, so no request can arrive
    /// while it is still being wired.
    bus: Arc<ThalamicBus>,
    /// The walks in flight, which outlive the requests that started them.
    ingests: Arc<crate::ingest_jobs::IngestJobs>,
    /// Fires once, when something asks the daemon to stop. Taken by whoever
    /// gets there first so a second /shutdown call is harmless.
    shutdown: Arc<Mutex<Option<oneshot::Sender<()>>>>,
    /// The project root resolved at startup (Task 2 re-file / J6): every
    /// caller-supplied path a handler acts on must resolve inside it, or
    /// inside `allowed_external_dirs`. Captured once, here, so a later
    /// environment change cannot move the boundary a request is judged
    /// against.
    startup_root: PathBuf,
    /// The `allowed_external_dirs` allowlist from the operator's config,
    /// loaded once at startup. Fail-soft toward EMPTY (never toward
    /// permissive): an unreadable config permits nothing outside the root.
    allowed_external_dirs: Vec<PathBuf>,
    /// Memory deduplication checker (None if disabled or misconfigured)
    deduplication_checker: Option<Arc<DeduplicationChecker>>,
    /// Guard validator for behavioral constraint checking
    guard_validator: Arc<crate::guard::GuardValidator>,
    /// The build this process was started from, for /info.
    build: BuildInfo,
    /// Per-user bearer token for authenticating HTTP requests. Generated on
    /// daemon startup and persisted to ~/.config/neurostrata/daemon.token.
    daemon_token: String,
    /// The operator token (DR-5), required in addition to the bearer on
    /// the destructive routes (/delete, /shutdown, /backup). Persisted to
    /// ~/.config/neurostrata/operator.token.
    operator_token: String,
    /// The watch service for daemon watch composition and HTTP parity shims.
    watch: Arc<crate::ingest_watch::IngestWatchService>,
    /// What a file touch has already sent each session, per epoch.
    delivered: crate::context::delivered::DeliveredLedger,
    /// Live real-time NeuroMesh nodes started through `/mesh/realtime`, keyed
    /// by mesh base root.
    mesh_nodes:
        Arc<Mutex<std::collections::BTreeMap<PathBuf, Arc<crate::synaptic_mesh::ActiveMeshNode>>>>,
}

#[derive(Deserialize)]
struct IngestReq {
    dir: String,
    namespace: String,
}

#[derive(Deserialize)]
struct BackupReq {
    dir: String,
}

#[derive(Deserialize)]
struct DeleteReq {
    namespace: String,
    id: String,
}

#[derive(Deserialize)]
struct ArchiveReq {
    namespace: String,
    id: String,
}

#[derive(Deserialize)]
struct EditReq {
    old_namespace: String,
    id: String,
    new_namespace: String,
    content: String,
    location: String,
}

#[derive(Deserialize)]
struct GraphQuery {
    namespace: Option<String>,
    /// Guinea-pig BUG-7: superseded rows are excluded by default here and
    /// carried marked when explicitly asked for.
    include_superseded: Option<bool>,
    /// Skip the namespace filter and return the whole store's graph: the CLI
    /// `export-graph` writes every namespace and must mean the same thing
    /// with or without a daemon.
    all: Option<bool>,
    /// Same shape as the CLI's `--include-archived`: tombstoned rows are
    /// hidden by default and surface when this is `true`.
    include_archived: Option<bool>,
    /// Optional, source-scoped compatibility override from the CLI.
    anchor_root: Option<String>,
    source_id: Option<String>,
    /// CLI `--clear`: flip export-freshness dirty flags to clean before
    /// exporting, so an operator-confirmed export is not refused by the
    /// freshness gate.
    #[serde(default)]
    pub clear: bool,
}

pub async fn start_daemon(
    embedder: Arc<dyn Embedder>,
    vector_store: Arc<dyn VectorStore>,
    deduplication_config: Option<DeduplicationConfig>,
) -> anyhow::Result<()> {
    // Auto-install detected CLI/terminal harness plugins fail-soft at startup
    // over the startup root and every configured project context directory, so
    // existing workspaces are upgraded immediately on daemon boot. This runs
    // here and not in `start_daemon_on` because the in-process test daemons
    // start there: they would write `.claude/` and `.NeuroStrata/plugins/`
    // into the directory `cargo test` runs in and into every configured
    // project.
    // Each harness config keeps its own namespace; a config naming none is
    // not written (an empty or made-up namespace is never written).
    match served_project_root() {
        Some(root) => {
            let _ = crate::task::harness_plugins::boot_install_plugins(&root);
        }
        None => tracing::info!(
            "the daemon's working folder is not a project; no plugins installed there"
        ),
    }
    if let Ok(cfg) = crate::config::Config::load() {
        for dir in cfg.project_contexts.values() {
            let _ = crate::task::harness_plugins::boot_install_project_context(dir);
        }
    }
    // Resolved once from flag, environment, config, or the built-in default;
    // no component keeps a private copy of the address. Tests pass an
    // ephemeral address to `start_daemon_on` directly.
    let addr = crate::daemon_addr::current_result()?;
    eprintln!(
        "NeuroStrata daemon address resolved: {}",
        addr.status_description()
    );
    start_daemon_on(
        addr.addr().to_string(),
        embedder,
        vector_store,
        deduplication_config,
    )
    .await
}

/// The pulse queue's bound. Ten thousand mutations is minutes of headroom at
/// the daemon's write rate; past it the bus drops oldest and says so in
/// `POST /bus/metrics` rather than growing without limit.
///
/// `pub(crate)` because `neurostrata-mcp bus-metrics` builds the same kind of
/// bus when no daemon is running to ask.
pub(crate) const BUS_CAPACITY: usize = 10_000;

/// Build the daemon's thalamic bus: the bounded queue and the four production
/// subscribers, wired to the store the daemon opened.
///
/// The store is attached *before* any subscriber registers: a registered
/// subscriber can be handed a pulse the moment one is emitted, and its
/// `SubscriberContext` must find the daemon's store, not the dispatcher's
/// inert stand-in. `dimensions` is the embedder's width because every
/// subscriber's row is a row like any other -- LadybugDB's `Memory.embedding`
/// is a fixed-size `FLOAT[N]`, and the wrong width is a rejected write.
///
/// `project_root` anchors `EpisodicPointerEcho`'s buffer. The production
/// caller is [`daemon_bus`], which passes [`served_project_root`]: `None`
/// when the daemon serves no project, and the echo then writes nothing.
/// Tests pass a scratch root.
///
/// The durable event outbox is opened from [`event_outbox_dir`] and attached
/// here, before any subscriber registers, so startup replay is queued ahead of
/// every live pulse. If it cannot open the bus still starts: audit and mesh
/// events fall back to the lossy queue and the failure is logged at `ERROR`
/// rather than taking the daemon down.
pub(crate) fn build_thalamic_bus(
    vector_store: Arc<dyn VectorStore>,
    dimensions: usize,
    project_root: impl Into<Option<PathBuf>>,
) -> Arc<ThalamicBus> {
    match event_outbox_dir() {
        Ok(dir) => build_thalamic_bus_at(vector_store, dimensions, project_root, dir),
        Err(err) => {
            // No home and no safe owner-only fallback: never replay a durable
            // file a different local user could have planted under /tmp.
            tracing::error!(
                "no safe durable event outbox location: {err}; audit and mesh events stay on the lossy bounded queue"
            );
            let bus = Arc::new(ThalamicBus::new(BUS_CAPACITY));
            register_default_subscribers(&bus, vector_store, dimensions, project_root);
            bus
        }
    }
}

pub(crate) async fn startup_recovery_pass(
    store: &Arc<dyn VectorStore>,
    bus: &Arc<ThalamicBus>,
) -> bool {
    let pulses = crate::task::replay_pending_completion_events(store, bus).await;
    // Legacy staged follow-ups whose parent already finished are opened in the
    // same recovery loop: the commit list did not exist when they were parked,
    // so nothing else would ever activate them.
    let activation = crate::task::activate_legacy_staged_follow_ups(store).await;
    let clean = pulses.emitted.is_empty()
        && !pulses.pending
        && activation.activated.is_empty()
        && !activation.pending;
    if !clean {
        tracing::warn!(
            "startup recovery pending: {} completion pulse(s), {} follow-up(s) activated, replay pending: {}, activation pending: {}; retrying",
            pulses.emitted.len(),
            activation.activated.len(),
            pulses.pending,
            activation.pending
        );
    }
    clean
}

pub(crate) async fn run_startup_recovery_loop(
    store: Arc<dyn VectorStore>,
    bus: Arc<ThalamicBus>,
    period: std::time::Duration,
) {
    let mut interval = tokio::time::interval(period);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        interval.tick().await;
        let _clean = startup_recovery_pass(&store, &bus).await;
        // Stay armed even after a clean pass: a completion whose emit fails
        // after this pass leaves a durable outbox row that must be replayed
        // without a daemon restart (ns-748).
    }
}

fn register_default_subscribers(
    bus: &Arc<ThalamicBus>,
    vector_store: Arc<dyn VectorStore>,
    dimensions: usize,
    project_root: impl Into<Option<PathBuf>>,
) {
    bus.attach_store(vector_store.clone());
    bus.register(Box::new(EpisodicPointerEcho::new(project_root)));
    bus.register(Box::new(ExportFreshnessDirty::new(dimensions)));
    bus.register(Box::new(GuardEventLog::new(dimensions)));
    bus.register(Box::new(
        crate::events::subscribers::PostIngestNormalize::new(),
    ));
    // Recovery runs once subscribers are in place: the bus cannot replay a
    // pulse lost between the parent's commit and `emit`. It uses durable
    // store state, not in-memory bus state, so it needs no old process. A
    // transient store error must not strand it until the next daemon
    // restart, and a later emit failure must not wait for a restart either.
    let replay_store = vector_store.clone();
    let replay_bus = Arc::clone(bus);
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn(crate::store::ladybug::in_background(
            "completion-replay",
            run_startup_recovery_loop(replay_store, replay_bus, std::time::Duration::from_secs(30)),
        ));
    } else {
        tracing::warn!(
            "no current tokio runtime; skipping startup recovery loop (pending completion events will not be replayed in this process)"
        );
    }
}

/// [`build_thalamic_bus`] with an explicit outbox directory. Production
/// resolves it from the environment; the durable-wiring test opens the same
/// directory twice (the restart half of the append/replay contract).
fn build_thalamic_bus_at(
    vector_store: Arc<dyn VectorStore>,
    dimensions: usize,
    project_root: impl Into<Option<PathBuf>>,
    outbox_dir: PathBuf,
) -> Arc<ThalamicBus> {
    let bus = match EventOutbox::open(&outbox_dir) {
        Ok(outbox) => Arc::new(ThalamicBus::with_outbox(
            BUS_CAPACITY,
            outbox,
            OutboxConfig::default(),
        )),
        Err(err) => {
            tracing::error!(
                "event outbox could not open at {}: {err}; audit and mesh events stay on the lossy bounded queue",
                outbox_dir.display()
            );
            Arc::new(ThalamicBus::new(BUS_CAPACITY))
        }
    };
    register_default_subscribers(&bus, vector_store, dimensions, project_root);
    bus
}

/// Env var naming the event outbox directory.
const EVENT_OUTBOX_DIR_ENV: &str = "NEUROSTRATA_EVENT_OUTBOX_DIR";

/// Where the durable event outbox lives: a sibling of the database, by
/// default, so it shares the database's backup and retention story and is
/// excluded from DB snapshots by construction (it is outside the DB file).
/// `NEUROSTRATA_EVENT_OUTBOX_DIR` overrides it for operators and tests.
///
/// Under `cargo test` an unset variable yields a fresh process-scoped temp
/// directory per bus, so a test binary never reads or writes the operator's
/// real outbox and parallel tests cannot replay each other's entries.
fn event_outbox_dir() -> Result<PathBuf, String> {
    if let Ok(val) = std::env::var(EVENT_OUTBOX_DIR_ENV) {
        if !val.trim().is_empty() {
            return Ok(PathBuf::from(val));
        }
    }
    #[cfg(test)]
    {
        Ok(std::env::temp_dir().join(format!(
            "neurostrata-test-event-outbox-{}-{}-{}",
            current_uid(),
            std::process::id(),
            uuid::Uuid::now_v7()
        )))
    }
    #[cfg(not(test))]
    {
        if let Ok(config) = crate::config::Config::from_default_path() {
            if let Some(parent) = config.db_path.parent() {
                return Ok(parent.join("event-outbox"));
            }
        }
        if let Some(home) = crate::util::home_dir() {
            return Ok(home
                .join(".config")
                .join("neurostrata")
                .join("event-outbox"));
        }
        // No home: never use a predictable shared-temp path. A durable WAL
        // there could be planted by another local user and replayed into the
        // mesh. Create a UID-scoped, owner-only directory instead and refuse
        // one that already exists with a foreign owner or loose permissions.
        #[cfg(unix)]
        {
            use std::os::unix::fs::{DirBuilderExt, MetadataExt};
            let dir =
                std::env::temp_dir().join(format!("neurostrata-{}-event-outbox", current_uid()));
            match std::fs::metadata(&dir) {
                Ok(meta) => {
                    if !meta.is_dir() || meta.uid() != current_uid() || meta.mode() & 0o077 != 0 {
                        return Err(format!(
                            "refusing insecure shared outbox directory {}",
                            dir.display()
                        ));
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    let mut builder = std::fs::DirBuilder::new();
                    builder.mode(0o700);
                    builder.create(&dir).map_err(|e| {
                        format!(
                            "could not create owner-only outbox directory {}: {e}",
                            dir.display()
                        )
                    })?;
                    let meta = std::fs::metadata(&dir).map_err(|e| e.to_string())?;
                    if meta.uid() != current_uid() || meta.mode() & 0o077 != 0 {
                        return Err(format!(
                            "refusing insecure shared outbox directory {}",
                            dir.display()
                        ));
                    }
                }
                Err(err) => {
                    return Err(format!(
                        "cannot inspect outbox directory {}: {err}",
                        dir.display()
                    ));
                }
            }
            Ok(dir)
        }
        #[cfg(not(unix))]
        {
            Err("no home directory and no owner-only fallback for the event outbox".to_string())
        }
    }
}

#[cfg(unix)]
fn current_uid() -> u32 {
    unsafe { libc::getuid() }
}

#[cfg(not(unix))]
fn current_uid() -> u32 {
    0
}

/// Env var naming the project the daemon serves.
const PROJECT_ROOT_ENV: &str = "NEUROSTRATA_PROJECT_ROOT";

/// The single reader of [`PROJECT_ROOT_ENV`]: both [`resolve_project_root`]
/// and [`served_project_root`] consume this, so the "unset or empty means
/// fall back" rule cannot drift between them.
fn project_root_env() -> Option<PathBuf> {
    std::env::var_os(PROJECT_ROOT_ENV)
        .filter(|root| !root.is_empty())
        .map(PathBuf::from)
}

/// The project the daemon serves, named by the operator. Under
/// `systemd --user` the daemon's cwd is `$HOME`, so the process directory is
/// not the tree any pulse belongs to; an echo written there lands in the
/// wrong project's buffer entirely (task-8 review, C2). The env var is what
/// a unit file or wrapper shell sets; the cwd stays as the fallback so a
/// plain `neurostrata-mcp daemon` on a developer's machine still serves the
/// tree it was started from. The cwd is only a served root when it is a
/// project and neither the home folder nor a filesystem root (the qualifier
/// [`served_project_root`] applies; this function also bounds caller paths,
/// so it answers even where nothing may be served).
///
/// This root also bounds caller-path checks, so it always answers; where the
/// daemon writes files is [`served_project_root`]'s answer.
pub(crate) fn resolve_project_root() -> PathBuf {
    match project_root_env() {
        Some(root) => root,
        None => match std::env::current_dir() {
            Ok(dir) => dir,
            // An empty root would make the echo path relative to the process
            // directory -- the very `$HOME` symptom the env anchor exists to
            // avoid, so say so instead of failing silently (task-8 review,
            // fix round 2, minor 1).
            Err(e) => {
                tracing::warn!(
                    "{PROJECT_ROOT_ENV} is unset and the process directory is unreadable ({e}); \
                     the pointer echo has no project root to anchor to"
                );
                PathBuf::new()
            }
        },
    }
}

/// The project the daemon writes plugin and session files into: the env var
/// as given, else the process directory only when it is a project (a git
/// checkout or a folder holding `.NeuroStrata/config.json`). An autostarted
/// daemon starts in the home folder or the binary's folder, and files written
/// there belong to no project, so then there is no served root.
///
/// Scope note: this answer gates the `.NeuroStrata/sessions/` pointers only.
/// The harness plugin refresh is driven by the configured projects instead,
/// so a daemon with no served root still refreshes plugins for every project
/// that has a `.NeuroStrata` folder; the two are deliberately not the same
/// set.
pub(crate) fn served_project_root() -> Option<PathBuf> {
    let env = project_root_env();
    // An unreadable cwd becomes the empty path, which is refused like a
    // filesystem root.
    let cwd = std::env::current_dir().unwrap_or_default();
    served_root_for(env, &cwd, crate::util::home_dir().as_deref())
}

fn served_root_for(env: Option<PathBuf>, cwd: &Path, home: Option<&Path>) -> Option<PathBuf> {
    if env.is_some() {
        return env;
    }
    // A workspace folder above checkouts still counts when it holds a
    // project config, so only these two refusals apply here.
    if matches!(
        crate::root_marker::refuse_root_target_with(cwd, home),
        Some("home folder" | "filesystem root")
    ) {
        return None;
    }
    // A bare `.NeuroStrata` folder is no proof: earlier daemons left
    // `plugins/` and `sessions/` in folders that are not projects. A git
    // checkout counts only when its top is no home folder (a dotfiles repo).
    let is_project = crate::paths::git_root_of_dir(&cwd.to_string_lossy()).is_some_and(|root| {
        crate::root_marker::refuse_root_target_with(Path::new(&root), home).is_none()
    }) || cwd.join(".NeuroStrata").join("config.json").is_file();
    is_project.then(|| cwd.to_path_buf())
}

/// The caller-path policy (Task 2 re-file / J6 / `neurostrata-p1ex`): may the daemon act on
/// this caller-supplied path? Canonicalize-then-check, following the
/// guard sandbox's pattern: an existing path is judged by its canonical
/// form (so a symlink planted inside the root that points outside it is
/// governed by its TARGET, not its spelling); a path that does not exist
/// yet — a backup destination — is judged by its nearest existing
/// ancestor plus a remainder of plain relative components (no `..`, so
/// the remainder cannot climb out of the canonical ancestor). The
/// resolved path must lie inside `root` or inside an
/// `allowed_external_dirs` entry; anything else is a refusal naming the
/// path, the root, and the config key.
///
/// This is the daemon half of the original Task 2, re-implemented
/// against the current tree: PR #29's merge resolution dropped the
/// daemon.rs half ("resolved in favor of current R19+ base"), leaving
/// the handlers consuming caller paths verbatim and the landed
/// `allowed_external_dirs` config key inert.
pub(crate) fn check_caller_path(
    raw: &Path,
    root: &Path,
    allowlist: &[PathBuf],
) -> Result<PathBuf, String> {
    // Containment compares std's canonical forms, which are uniform (on
    // Windows always `\\?\`); only the answer is simplified to `C:\...`.
    // dunce keeps a path past MAX_PATH verbatim, so comparing dunce forms
    // would put a long descendant outside a short root.
    let canonical_root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let resolved = resolve_caller_path(raw)?;
    let answer = || dunce::simplified(&resolved).to_path_buf();
    if canonical_contains(&canonical_root, &resolved) {
        return Ok(answer());
    }
    for entry in allowlist {
        let canonical_entry = std::fs::canonicalize(entry).unwrap_or_else(|_| entry.to_path_buf());
        if canonical_contains(&canonical_entry, &resolved) {
            return Ok(answer());
        }
    }
    Err(format!(
        "refused: {} resolves to {}, which is outside the project root {}; \
         to permit it, add the directory to allowed_external_dirs in \
         ~/.config/neurostrata/config.json",
        raw.display(),
        resolved.display(),
        canonical_root.display()
    ))
}

/// Containment decision for caller paths, factored out so the prefix form is
/// explicit and testable. Both arguments must come from
/// `std::fs::canonicalize`, which on Windows always yields the uniform
/// `\\?\C:\...` spelling; a path past MAX_PATH and a short root then share
/// the same prefix form. Passing a `dunce`-simplified root here would put a
/// long, authorized descendant outside its own root (PR #386 review P2).
/// Simplification belongs only in `check_caller_path`'s outward `answer`.
fn canonical_contains(root: &Path, candidate: &Path) -> bool {
    candidate.starts_with(root)
}

/// Resolve `raw` to the canonical path it names, per [`check_caller_path`].
///
/// A relative `raw` is resolved against the daemon's working directory —
/// the baseline handler semantics, from before this policy existed, when
/// handlers consumed caller paths joined onto the process CWD verbatim.
/// The choice is recorded here deliberately: containment is judged on
/// the resolved ABSOLUTE path, so the CWD base can make a relative path
/// refuse, but can never widen what it reaches.
fn resolve_caller_path(raw: &Path) -> Result<PathBuf, String> {
    let absolute = if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        // Relative: the daemon's CWD is the base (see the doc comment —
        // baseline semantics; containment judges the absolute result).
        std::env::current_dir()
            .map(|cwd| cwd.join(raw))
            .unwrap_or_else(|_| raw.to_path_buf())
    };
    if let Ok(canonical) = std::fs::canonicalize(&absolute) {
        return Ok(canonical);
    }
    // Walk up to the nearest existing ancestor; the components below it
    // must each be one plain name. `file_name` is `None` for `..`, `.`,
    // and the filesystem root, so a remainder spelled with `..` ends here
    // as a refusal rather than being joined onto the canonical ancestor.
    let mut cursor = absolute.clone();
    let mut remainder: Vec<std::ffi::OsString> = Vec::new();
    loop {
        if let Ok(canonical) = std::fs::canonicalize(&cursor) {
            let mut resolved = canonical;
            for name in remainder.iter().rev() {
                resolved.push(name);
            }
            return Ok(resolved);
        }
        match (
            cursor.file_name().map(|n| n.to_os_string()),
            cursor.parent(),
        ) {
            (Some(name), Some(parent)) => {
                remainder.push(name);
                cursor = parent.to_path_buf();
            }
            _ => {
                return Err(format!(
                    "refused: {} cannot be resolved — it has no existing ancestor \
                     on this machine, or its non-existent remainder is not plain \
                     relative components",
                    raw.display()
                ));
            }
        }
    }
}

/// The `allowed_external_dirs` allowlist from the operator's config file.
/// Fail-soft toward EMPTY (never toward permissive): an unreadable config
/// permits nothing outside the project root, and says so in the log.
fn load_allowed_external_dirs() -> Vec<PathBuf> {
    let Ok(path) = crate::config::Config::default_path() else {
        return Vec::new();
    };
    if !path.exists() {
        return Vec::new();
    }
    match crate::config::Config::load_from(&path) {
        Ok(config) => config.allowed_external_dirs,
        Err(e) => {
            tracing::warn!(
                "could not read {} for allowed_external_dirs; treating the \
                 allowlist as empty: {e}",
                path.display()
            );
            Vec::new()
        }
    }
}

/// The daemon's own bus. The only production path into [`build_thalamic_bus`]:
/// startup and the tests construct through here, so the anchor the
/// subscribers get is the one the daemon resolved, not a second guess made
/// at each call site.
pub(crate) fn daemon_bus(
    vector_store: Arc<dyn VectorStore>,
    dimensions: usize,
) -> Arc<ThalamicBus> {
    build_thalamic_bus(vector_store, dimensions, served_project_root())
}

/// How often the mesh-worker drains the outbox when no mutation wakes it first.
const MESH_DRAIN_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);

/// If the served project is joined to a mesh, register the mesh-outbox
/// subscriber and spawn the drain loop plus the session-start/periodic pull
/// triggers. No mesh → nothing is registered, so
/// the bus stays at its four production subscribers (the daemon tests assert
/// exactly four). The mesh is resolved through the project-side pointer — the same
/// path `MeshService` uses — so "joined" means the same thing here as at the
/// CLI. This is the *only* daemon-side touch the mesh publish path needs.
fn wire_mesh_publish(
    bus: &Arc<ThalamicBus>,
    vector_store: Arc<dyn VectorStore>,
    embedder: Arc<dyn Embedder>,
) {
    let project_root = resolve_project_root();
    // Fail closed as soon as configuration indicates a mesh publish path: a
    // pointer that exists but cannot be read still means the project is joined,
    // and checked emits must keep failing rather than accept a sync record on
    // the lossy queue.
    if crate::synaptic_mesh::storage::MeshStorage::pointer_path(&project_root).exists() {
        bus.expect_mesh_durability();
    }
    let (mesh_id, mesh_dir) =
        match crate::synaptic_mesh::storage::MeshStorage::read_pointer(&project_root) {
            Ok(Some((mesh_id, dir, _remote))) => (mesh_id, dir),
            Ok(None) => return,
            Err(e) => {
                tracing::warn!("mesh pointer unreadable; mesh outbox disabled: {e}");
                return;
            }
        };
    // The project IS joined to a mesh. From here on a checked mesh emit must
    // either be durably appended and acknowledged by `MeshOutbox`, or fail:
    // if the wiring below cannot register the subscriber, the memory-write
    // paths must not silently report a sync record the mesh never received.
    bus.expect_mesh_durability();

    let outbox_dir = crate::synaptic_mesh::outbox::outbox_dir_for(&mesh_dir);
    let wake = Arc::new(tokio::sync::Notify::new());
    // The publish-side epoch gate needs the manifest epoch at wiring time: the
    // subscriber stamps it into every captured entry so the worker can
    // quarantine a pre-purge entry at drain time.
    let epoch = match crate::synaptic_mesh::storage::MeshStorage::open(&mesh_dir) {
        Ok(m) => m.manifest().epoch,
        Err(e) => {
            tracing::warn!("mesh manifest unreadable; mesh outbox disabled: {e}");
            return;
        }
    };
    // Stamp every checked mesh emit with the mesh + epoch that owns it, so a
    // replay after a mesh switch or purge keeps its original destination.
    bus.set_mesh_binding(crate::events::MeshCapture { mesh_id, epoch });
    match crate::events::subscribers::MeshOutbox::new_bound(
        outbox_dir.clone(),
        wake.clone(),
        epoch,
        mesh_id,
    ) {
        Ok(sub) => {
            bus.register(Box::new(sub));
        }
        Err(e) => {
            tracing::warn!(
                "mesh outbox could not open {}; disabled: {e}",
                outbox_dir.display()
            );
            return;
        }
    }
    let store_for_drain = vector_store.clone();
    tokio::spawn(crate::store::ladybug::in_background(
        "mesh-drain",
        mesh_drain_loop(project_root.clone(), wake, store_for_drain, bus.clone()),
    ));

    // Session start (spec §Triggers): ONE best-effort pull + validation,
    // never blocking startup beyond a 5s timeout and never crashing it.
    tokio::spawn(crate::store::ladybug::in_background(
        "mesh-pull",
        session_start_mesh_pull(project_root.clone(), vector_store.clone(), embedder.clone()),
    ));

    // Consented periodic fetch (spec §Triggers: "optionally consented
    // periodic fetch"): only runs when the mesh manifest's policy opts in
    // (`policy.auto_pull_interval_secs`), never on a bare timer otherwise.
    if let Some(interval) = auto_pull_interval(&mesh_dir) {
        tokio::spawn(crate::store::ladybug::in_background(
            "mesh-pull",
            periodic_mesh_pull(project_root, interval, vector_store, embedder),
        ));
    } else {
        tracing::debug!("mesh policy has no auto_pull_interval_secs — no periodic pull scheduled");
    }
}

/// The 5s ceiling spec §Triggers puts on a session-start pull: fail-soft
/// both over time (timeout) and on outcome (errors logged, never propagated).
const MESH_PULL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// One throttled (≤5s) best-effort pull for the given project: resolves the
/// pointer, runs the slice-4 import/replay, and reports — errors that would
/// wedge startup become log lines. Returns the report (or `None` on
/// timeout) so the caller decides the logging level.
async fn pull_mesh_once(
    project_root: &Path,
    vector_store: &Arc<dyn VectorStore>,
    embedder: &Arc<dyn Embedder>,
) -> Option<String> {
    let arguments = serde_json::json!({ "project_root": project_root.display().to_string() });
    match tokio::time::timeout(
        MESH_PULL_TIMEOUT,
        crate::synaptic_mesh::import::handle_mesh_pull(
            &arguments,
            vector_store.clone(),
            embedder.clone(),
        ),
    )
    .await
    {
        Ok(report) => Some(report),
        Err(_) => {
            tracing::warn!(
                "mesh pull timed out after 5s; session start is unaffected — try `neurostrata-mcp mesh pull`"
            );
            None
        }
    }
}

/// The session-start trigger body: run the throttled pull once and record
/// the outcome in the daemon log (and stderr, which the daemon runner
/// surfaces). Never panics, never blocks the caller — it only ever runs on
/// its own spawned task.
async fn session_start_mesh_pull(
    project_root: PathBuf,
    vector_store: Arc<dyn VectorStore>,
    embedder: Arc<dyn Embedder>,
) {
    if let Some(report) = pull_mesh_once(&project_root, &vector_store, &embedder).await {
        eprintln!("mesh session-start pull: {report}");
        if report.starts_with("error:") {
            tracing::warn!("mesh session-start pull failed (non-blocking): {report}");
        } else {
            tracing::info!("mesh session-start pull: {report}");
        }
    }
}

/// The consented periodic fetch loop (spec §Triggers): after the first
/// (immediately-due) interval tick is consumed, one throttled pull per
/// cadence tick, every failure a log line. The cadence comes from the mesh
/// manifest's `policy.auto_pull_interval_secs` — the "consented" part.
async fn periodic_mesh_pull(
    project_root: PathBuf,
    interval: std::time::Duration,
    vector_store: Arc<dyn VectorStore>,
    embedder: Arc<dyn Embedder>,
) {
    let mut ticker = tokio::time::interval(interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    ticker.tick().await; // tokio intervals fire immediately; the startup pull already ran
    loop {
        ticker.tick().await;
        if let Some(report) = pull_mesh_once(&project_root, &vector_store, &embedder).await {
            if report.starts_with("error:") {
                tracing::warn!("mesh periodic pull failed (non-blocking): {report}");
            } else {
                tracing::info!("mesh periodic pull: {report}");
            }
        }
    }
}

/// The consent gate: a policy-set cadence, clamped to a 60s floor so a
/// mistyped 0/1 cannot hot-loop the remote. `None` = no consent, no loop.
fn auto_pull_interval(mesh_dir: &Path) -> Option<std::time::Duration> {
    match crate::synaptic_mesh::storage::MeshStorage::open(mesh_dir) {
        Ok(storage) => auto_pull_interval_for_policy(&storage.manifest().policy),
        Err(e) => {
            tracing::warn!("mesh manifest unreadable; periodic pull not scheduled: {e}");
            None
        }
    }
}

fn auto_pull_interval_for_policy(
    policy: &crate::synaptic_mesh::manifest::MeshPolicy,
) -> Option<std::time::Duration> {
    policy
        .auto_pull_interval_secs
        .map(|secs| std::time::Duration::from_secs(secs.max(60)))
}

/// The drain loop: once per interval, or as soon as a subscriber appends an
/// entry (the `Notify` edge). A drain is synchronous git + file I/O, so it is
/// called directly rather than awaited — the mesh repo is tiny and the
/// interval is seconds, so it never meaningfully blocks the executor.
async fn mesh_drain_loop(
    project_root: PathBuf,
    wake: Arc<tokio::sync::Notify>,
    store: Arc<dyn VectorStore>,
    bus: Arc<ThalamicBus>,
) {
    let mut interval = tokio::time::interval(MESH_DRAIN_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // Publish-side binding last applied. Re-resolving the pointer each tick
    // lets a mesh switch or epoch purge rebind the subscriber at runtime.
    let mut bound: Option<(uuid::Uuid, u32)> = None;
    loop {
        tokio::select! {
            _ = interval.tick() => {}
            _ = wake.notified() => {}
        }
        drain_mesh_once(&project_root, &store, &bus, &mut bound).await;
    }
}

fn try_rebind_mesh(
    bus: &ThalamicBus,
    bound: &mut Option<(uuid::Uuid, u32)>,
    mesh_id: uuid::Uuid,
    epoch: u32,
    outbox_dir: &std::path::Path,
) {
    let capture = crate::events::MeshCapture { mesh_id, epoch };
    match bus.refresh_mesh_subscriber(capture, outbox_dir) {
        Ok(()) => {
            bus.set_mesh_binding(capture);
            *bound = Some((mesh_id, epoch));
        }
        Err(e) => {
            tracing::warn!(
                mesh_id = %mesh_id,
                epoch,
                outbox = %outbox_dir.display(),
                "mesh subscriber rebind failed; keeping previous binding for retry: {e}"
            );
        }
    }
}

/// One drain of the served project's mesh. Re-resolves the pointer each tick
/// so a leave/rejoin during a session is picked up; every failure is a logged
/// no-op, never a daemon crash.
async fn drain_mesh_once(
    project_root: &std::path::Path,
    store: &Arc<dyn VectorStore>,
    bus: &Arc<ThalamicBus>,
    bound: &mut Option<(uuid::Uuid, u32)>,
) {
    use crate::synaptic_mesh::{
        mesh_service::resolve_node_id,
        outbox::{outbox_dir_for, Outbox},
        storage::MeshStorage,
        worker::drain_once,
    };

    let mesh_dir = match MeshStorage::read_pointer(project_root) {
        Ok(Some((mesh_id, dir, _remote))) => {
            // Rebind the PUBLISH side when the pointer changes: the drain side
            // already re-resolves it, but captures must not keep flowing to a
            // mesh the project left.
            let epoch = MeshStorage::open(&dir).map(|m| m.manifest().epoch).ok();
            if let Some(epoch) = epoch {
                if bound.as_ref() != Some(&(mesh_id, epoch)) {
                    let outbox_dir = outbox_dir_for(&dir);
                    try_rebind_mesh(bus.as_ref(), bound, mesh_id, epoch, &outbox_dir);
                }
            }
            dir
        }
        Ok(None) => return,
        Err(e) => {
            tracing::warn!(
                "mesh pointer read failed for {}: {e}",
                project_root.display()
            );
            return;
        }
    };
    let node_id = resolve_node_id();
    let mesh = match MeshStorage::open(&mesh_dir) {
        Ok(m) => m,
        Err(e) => {
            tracing::warn!("mesh drain skipped: {e}");
            return;
        }
    };
    let namespaces = mesh.manifest().namespaces.clone();
    let epoch = mesh.manifest().epoch;
    let outbox = match Outbox::open(&outbox_dir_for(&mesh_dir)) {
        Ok(o) => o,
        Err(e) => {
            tracing::warn!("mesh drain skipped: {e}");
            return;
        }
    };

    // R9: source-to-mesh reconciliation — re-emit any shareable memory in the
    // store that has no corresponding mesh record file. Closes the lossy-bus
    // loss window: dropped pulses are re-discovered on the next drain.
    if let Err(e) = crate::events::subscribers::mesh_outbox::MeshOutbox::reconcile(
        store.as_ref(),
        &mesh_dir,
        &outbox,
        &namespaces,
        epoch,
    )
    .await
    {
        tracing::warn!("mesh outbox reconcile failed: {e}");
    }
    match drain_once(&outbox, &mesh, &node_id) {
        Ok(report) if report.pending_seen > 0 => {
            tracing::debug!(
                applied = report.applied,
                skipped = report.skipped,
                quarantined = report.quarantined,
                already_applied = report.already_applied,
                committed = report.committed,
                "mesh outbox drained"
            );
            for line in &report.quarantined_entries {
                tracing::warn!(entry = %line, "mesh outbox entry quarantined (old epoch)");
            }
            if let Some(err) = &report.bundle_error {
                tracing::warn!(error = %err, "mesh compressed bundle write failed during drain");
            }
        }
        Ok(_) => {}
        Err(e) => tracing::warn!("mesh drain failed: {e}"),
    }
}

/// The daemon's HTTP routes with auth and caller-store middleware. Kept as
/// the first `Router::new()` in this file: check-release-references.sh reads
/// the production route list from it.
fn daemon_router(state: AppState) -> Router {
    let app = Router::new()
        .route("/health", get(|| async { "ok" }))
        .route("/info", get(handle_info))
        .route("/graph", get(handle_get_graph))
        .route("/ingest", post(handle_ingest))
        .route("/ingest-scip", post(handle_ingest_scip))
        .route("/delete", post(handle_delete))
        .route("/memory/archive", post(handle_memory_archive))
        .route("/edit", post(handle_edit))
        .route("/set-metadata", post(handle_set_metadata))
        .route("/validate", post(handle_validate))
        .route("/mcp", post(handle_mcp))
        .route("/backup", post(handle_backup))
        .route("/export-graph", post(handle_export_graph))
        .route("/tasks/import", post(handle_tasks_import))
        .route("/cli/read", post(handle_cli_read))
        .route("/cli/root", post(handle_cli_root))
        .route("/tasks/gate", post(handle_tasks_gate))
        .route("/bus/metrics", post(handle_bus_metrics))
        .route("/sparql", post(handle_http_sparql))
        .route("/graphql", post(handle_http_graphql))
        .route("/chat/ask", post(handle_http_chat_ask))
        .route(
            "/storage/status",
            get(handle_http_storage_status).post(handle_http_storage_status),
        )
        .route("/learning/status", get(handle_http_learning_status))
        .route("/learning/control", post(handle_http_learning_control))
        .route("/action", post(handle_http_action))
        .route("/scenario", post(handle_http_scenario))
        .route("/object-view", post(handle_http_object_view))
        .route("/locate", post(handle_http_locate))
        .route("/diff-tour", post(handle_http_diff_tour))
        .route("/insights", post(handle_http_insights))
        .route("/taxonomy", post(handle_http_taxonomy))
        .route("/ontology-catalog", post(handle_http_ontology_catalog))
        .route("/data-connector", post(handle_http_data_connector))
        .route("/vault-sync", post(handle_http_vault_sync))
        .route("/mesh/realtime", post(handle_http_mesh_realtime))
        .route("/shutdown", post(handle_shutdown))
        .route("/ingest/watch/status", get(handle_ingest_watch_status))
        .route("/ingest/watch/unwatch", post(handle_ingest_watch_unwatch))
        .with_state(state.clone())
        .layer(axum::middleware::from_fn_with_state(state, auth_middleware));
    // Outermost, so every route's store handle is set before auth runs.
    app.layer(axum::middleware::from_fn(store_caller_middleware))
}

#[allow(clippy::manual_is_multiple_of)]
pub(crate) async fn start_daemon_on(
    bind_addr: String,
    embedder: Arc<dyn Embedder>,
    vector_store: Arc<dyn VectorStore>,
    deduplication_config: Option<DeduplicationConfig>,
) -> anyhow::Result<()> {
    crate::daemon_addr::validate_loopback_addr(&bind_addr, "daemon bind address")?;
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();

    // Program Task 3 (c): classify procedure rows written before trust
    // stamping existed, once at store open, before anything serves.
    // Provenance decides: unstamped + no mesh provenance is local
    // authorship; unstamped + imported stays unfired. Counts are logged
    // inside the pass when it stamps anything.
    crate::synaptic_mesh::import::backfill_imported_procedure_trust(&vector_store).await;

    // Initialize deduplication checker if config provided.
    // The `provider: DedupProviderMode::None` alone disables dedup learning;
    // otherwise the provider selection mode determines which provider to use.
    let deduplication_checker = if let Some(config) = deduplication_config {
        // `none` mode disables dedup, baseline write path is allowed
        if config.provider == DedupProviderMode::None {
            tracing::debug!("Deduplication explicitly disabled via provider: none");
            None
        } else {
            match DeduplicationChecker::new(config) {
                Ok(checker) => {
                    tracing::info!("Memory deduplication enabled with judgment model");
                    let checker = Arc::new(checker);
                    // One-shot provider health probe at startup; the result only
                    // informs the log (baseline write path stays allowed).
                    tokio::spawn({
                        let probe = checker.clone();
                        async move {
                            let healthy = probe.health_check().await;
                            tracing::debug!(healthy, "Dedup judgment provider health probe");
                        }
                    });
                    Some(checker)
                }
                Err(e) => {
                    tracing::warn!("Failed to initialize deduplication checker: {}", e);
                    // Provider errors allow the baseline write path
                    None
                }
            }
        }
    } else {
        None
    };

    // Initialize guard validator for behavioral constraint checking
    let guard_validator = Arc::new(
        crate::guard::GuardValidator::new(vector_store.clone(), embedder.clone(), "guard").await,
    );

    // Generate or load the per-user daemon bearer token. Stored at
    // ~/.config/neurostrata/daemon.token (mode 0600) so CLI clients can read it.
    let daemon_token = load_or_create_daemon_token();
    // The operator token (DR-5), same directory and mode: the destructive
    // routes require it in addition to the bearer.
    let operator_token = load_or_create_operator_token();

    // The thalamic bus, built before anything can serve -- a request that
    // lands on the first accepted connection emits into a wired bus or
    // reports its metrics, never into a bus under construction. The
    // embedder's width is read here because `embedder` moves into the
    // state below.
    let bus = daemon_bus(vector_store.clone(), embedder.dimensions());

    // The mesh publish path, wired only when this project has joined a mesh.
    // Must run after the bus exists (so the subscriber can register) and
    // before the HTTP server binds (so no request can miss an emitted pulse).
    // The store + embedder thread through for the session-start/periodic
    // pull triggers (spec §Triggers): fail-soft, timeout-capped spawns.
    wire_mesh_publish(&bus, vector_store.clone(), embedder.clone());

    let startup_root = resolve_project_root();

    // Kept here as well as in the state, because stopping has to wait for it.
    let ingests = Arc::new(crate::ingest_jobs::IngestJobs::new());
    let fingerprint = exe_fingerprint();
    // Watch service composition root
    let allowed_external_dirs = load_allowed_external_dirs();
    let watch_service = {
        // Fail closed: a config path we cannot resolve must not silently
        // relocate the durable watch registry into the process CWD.
        let config_path = crate::config::Config::default_path()
            .map_err(|e| anyhow::anyhow!("watch registry config path unavailable: {e}"))?;
        let registry_path = config_path
            .parent()
            .ok_or_else(|| anyhow::anyhow!("watch registry config path has no parent directory"))?
            .join("watch_registrations.json");

        let event_source = crate::ingest_watch::NotifyEventSource::new()
            .map_err(|e| anyhow::anyhow!("failed to create watch event source: {e}"))?;

        let registration_store = Arc::new(crate::ingest_watch::JsonFileRegistrationStore::new(
            registry_path,
        ));

        let trigger = Arc::new(crate::ingest_watch::IngestJobsTrigger::new(
            ingests.clone(),
            crate::parser::schema::ParserSchema::load(include_str!("schema.json"))
                .map_err(|e| anyhow::anyhow!("schema load failed: {e}"))?,
            embedder.clone(),
            vector_store.clone(),
        ));

        Arc::new(crate::ingest_watch::IngestWatchService::new(
            Box::new(event_source),
            registration_store,
            trigger,
            startup_root.clone(),
            allowed_external_dirs.clone(),
        ))
    };

    let state = AppState {
        embedder,
        vector_store: vector_store.clone(),
        bus,
        ingests: ingests.clone(),
        shutdown: Arc::new(Mutex::new(Some(shutdown_tx))),
        deduplication_checker,
        guard_validator,
        startup_root: startup_root.clone(),
        allowed_external_dirs,
        build: BuildInfo {
            version: env!("CARGO_PKG_VERSION"),
            exe_hash: fingerprint.0,
            exe_len: fingerprint.1,
            pid: std::process::id(),
            started_at: chrono::Utc::now().timestamp(),
        },
        daemon_token: daemon_token.clone(),
        operator_token: operator_token.clone(),
        watch: watch_service.clone(),
        delivered: crate::context::delivered::DeliveredLedger::default(),
        mesh_nodes: Arc::new(Mutex::new(std::collections::BTreeMap::new())),
    };

    // Start the watch service (load registry, canonicalize roots, activate notify watchers)
    watch_service
        .start()
        .await
        .map_err(|e| anyhow::anyhow!("watch service start failed: {e}"))?;

    // Spawn the watch event loop with its own shutdown channel
    let (watch_shutdown_tx, watch_shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let watch_handle = tokio::spawn(crate::store::ladybug::in_background(
        "watch",
        watch_service.run(watch_shutdown_rx),
    ));

    let app = daemon_router(state.clone());

    // Bound the loss window for anything that kills us without warning.
    //
    // This is the ONLY place a checkpoint happens while the daemon is serving.
    // It used to run inside each write handler, which looked safer and was far
    // worse: a checkpoint waits for every active transaction to drain, and
    // under a steady stream of queries that window never opens, so the engine
    // blocked for its own timeout -- around two and a half minutes -- with the
    // caller still waiting on the response (bead neurostrata-3fi.6.4). Out here
    // a failure costs a retry instead of a request, and the write is already in
    // the log either way.
    // Read-only hygiene knobs: load without materializing a config file.
    let hygiene: crate::storage::StorageHygieneConfig = match crate::config::Config::load() {
        Ok(c) => c.storage_hygiene,
        Err(e) => {
            tracing::warn!("periodic hygiene failed to load Config, using default: {e}");
            Default::default()
        }
    };

    let periodic_store = vector_store.clone();
    // Stopped before the final checkpoint, not aborted: a checkpoint it has
    // already started runs on a blocking thread that abort cannot reach, and the
    // final checkpoint would then contend with it.
    let (stop_periodic, mut periodic_stopped) = tokio::sync::watch::channel(false);
    // The memory time series stops on the same signal (see procmem).
    crate::procmem::mark_daemon_process();
    let memory_sampler = crate::procmem::spawn_sampler(periodic_stopped.clone());
    // Dropped, and so stopped, when the daemon returns.
    let mut turn_watch = tokio::task::JoinSet::new();
    if let Some(store) = crate::traits::VectorStore::as_any(vector_store.as_ref())
        .downcast_ref::<crate::store::LadybugStore>()
    {
        turn_watch.spawn(store.watch_held_turn());
    }
    let periodic = async move {
        let mut wait = CHECKPOINT_INTERVAL;
        let mut notes = checkpoint_notes::PeriodicNotes::default();
        let mut wal_warned = false;

        loop {
            tokio::select! {
                _ = tokio::time::sleep(wait) => {}
                _ = periodic_stopped.changed() => break,
            }

            if !periodic_store.is_dirty() {
                wait = CHECKPOINT_INTERVAL;
                continue;
            }

            match periodic_store.checkpoint().await {
                Ok(()) => {
                    // Post-checkpoint hygiene: flush buffered time-series
                    // metrics into the MemoryMetric table and warn once per
                    // WAL-growth excursion past the configured threshold.
                    let ls = crate::traits::VectorStore::as_any(periodic_store.as_ref())
                        .downcast_ref::<crate::store::LadybugStore>();
                    if let Some(ls) = ls {
                        if let Err(e) = ls.flush_metrics().await {
                            tracing::warn!("periodic flush_metrics failed: {e}");
                        }
                        match crate::storage::compute_storage_status(ls.local_path(), &hygiene) {
                            status if status.wal_warn_threshold_exceeded => {
                                if !wal_warned {
                                    crate::util::stderr_line(format_args!(
                                        "WARNING: the WAL has grown to {} bytes, beyond the configured warn threshold ({}). Checkpoints remove it; growth between checkpoints is what needs watching.",
                                        status.wal_bytes, hygiene.wal_warn_bytes
                                    ));
                                    wal_warned = true;
                                }
                            }
                            _ => wal_warned = false,
                        }
                    }
                    notes.succeeded();
                    wait = CHECKPOINT_INTERVAL;
                }
                Err(e) => {
                    wait = notes.failed(
                        &e,
                        periodic_store.as_ref(),
                        CHECKPOINT_INTERVAL,
                        checkpoint_backoff,
                    );
                }
            }
        }
    };
    let periodic = tokio::spawn(crate::store::ladybug::in_background("checkpoint", periodic));

    let listener = tokio::net::TcpListener::bind(&bind_addr).await?;
    crate::util::stderr_line(format_args!("NeuroStrata Daemon listening on {bind_addr}"));
    let cause = Arc::new(Mutex::new(ShutdownCause::Requested));
    let recorded_cause = cause.clone();
    let serve_result = axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            let why = shutdown_signal(shutdown_rx).await;
            *recorded_cause.lock().unwrap_or_else(|e| e.into_inner()) = why;
        })
        .await;

    let cause = cause.lock().map(|c| *c).unwrap_or(ShutdownCause::Requested);

    // Stop the watch event loop and wait for it to finish before checkpointing.
    // Do this before propagating a serve error so a failed startup never
    // strands the spawned run() task.
    let _ = watch_shutdown_tx.send(());
    if let Err(e) = watch_handle.await {
        tracing::warn!("watch service task join error: {e}");
    }

    serve_result?;

    // An ingest runs detached from the request that started it, so the graceful
    // shutdown above did not wait for it. Stopping without waiting left the
    // runtime to drop the walk after it had cleared the namespace but before it
    // had rebuilt or relinked it. The periodic checkpoint keeps running
    // meanwhile, and is stopped only once the walk is done.
    if !ingests.wait_idle(ingest_wait_budget(cause)).await {
        crate::util::stderr_line(format_args!(
            "WARNING: an ingest was still running when the daemon had to stop, so its namespace may be only partly rebuilt. Ingest it again."
        ));
    }

    let _ = stop_periodic.send(true);
    if let Err(e) = periodic.await {
        tracing::warn!("periodic checkpoint task join error: {e}");
    }
    let _ = memory_sampler.await;

    // The whole point of stopping gracefully: get everything on disk before exit.
    // A checkpoint needs every transaction to drain, and detached work such as
    // access counting can still be finishing, so a refusal is retried rather
    // than accepted. Exiting after one that never succeeded is an error.
    let deadline = tokio::time::Instant::now() + final_checkpoint_budget(cause);
    let mut failures: u32 = 0;
    loop {
        match vector_store.checkpoint().await {
            Ok(()) => {
                crate::util::stderr_line(format_args!(
                    "Checkpoint complete. NeuroStrata Daemon stopped."
                ));
                // Release the store lock deterministically: drop our handle to
                // the database so the engine closes its files before exit,
                // rather than relying on process teardown or stale-lock
                // reclamation by the next start.
                drop(vector_store);
                return Ok(());
            }
            Err(e) => {
                failures += 1;
                let wait = checkpoint_backoff(failures);
                let past_deadline = tokio::time::Instant::now() + wait > deadline;
                if let Some(stop) = checkpoint_notes::final_failure(
                    &e,
                    vector_store.as_ref(),
                    failures,
                    wait,
                    past_deadline,
                ) {
                    drop(vector_store);
                    return Err(stop);
                }
                tokio::time::sleep(wait).await;
            }
        }
    }
}

async fn handle_get_graph(
    State(state): State<AppState>,
    Query(query): Query<GraphQuery>,
) -> Result<Json<serde_json::Value>, (axum::http::StatusCode, String)> {
    let requested = query.namespace.as_deref().unwrap_or("global");
    namespace_refusal(requested)?;
    let ns = crate::server::resolve_namespace(&state.vector_store, requested).await;
    let project_contexts = crate::config::Config::load()
        .map(|c| c.project_contexts)
        .unwrap_or_default();
    let anchor_root = query.anchor_root.as_deref().map(Path::new);
    let anchor_override =
        crate::source_context::scoped_anchor_override(anchor_root, query.source_id.as_deref());

    if query.clear {
        if let Err(e) = crate::events::clear_export_freshness(state.vector_store.as_ref()).await {
            eprintln!("Warning: failed to clear export freshness: {e}");
        }
    }

    // VectorStore exposes no namespaced graph read, so this serves
    // `export_graph()` (the whole graph) and filters by namespace. Adding a
    // `get_graph_by_namespace` to VectorStore would drop the filter step.
    let data = state
        .vector_store
        .export_graph(
            query.include_superseded.unwrap_or(false),
            query.include_archived.unwrap_or(false),
            &project_contexts,
            anchor_override.as_ref(),
        )
        .await
        .map_err(|e| {
            tracing::warn!("handle_get_graph export_graph failed: {e}");
            (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
        })?;

    if query.all.unwrap_or(false) {
        return Ok(Json(data));
    }

    // We can just return it all and let the client filter, or we can filter it here.
    // The Tauri backend did: "MATCH (n:Memory) WHERE n.namespace = 'global' OR n.namespace = '{ns}'"
    // Let's filter it.
    let mut filtered_nodes = Vec::new();
    let mut filtered_links = Vec::new();
    let mut allowed_ids = std::collections::HashSet::new();

    if let Some(nodes) = data.get("nodes").and_then(|n| n.as_array()) {
        for node in nodes {
            if let Some(n_ns) = node.get("namespace").and_then(|ns| ns.as_str()) {
                if n_ns == "global" || n_ns == ns {
                    filtered_nodes.push(node.clone());
                    if let Some(id) = node.get("id").and_then(|i| i.as_str()) {
                        allowed_ids.insert(id.to_string());
                    }
                }
            }
        }
    }

    // export_graph emits "links"; reading "edges" here served an edgeless graph.
    if let Some(links) = data.get("links").and_then(|l| l.as_array()) {
        for link in links {
            let source = link.get("source").and_then(|s| s.as_str()).unwrap_or("");
            let target = link.get("target").and_then(|s| s.as_str()).unwrap_or("");
            if allowed_ids.contains(source) && allowed_ids.contains(target) {
                filtered_links.push(link.clone());
            }
        }
    }

    Ok(Json(serde_json::json!({
        "nodes": filtered_nodes,
        "links": filtered_links
    })))
}

/// The caller-path policy as a handler refusal (Task 2 re-file / J6):
/// the path is validated through [`check_caller_path`] BEFORE any use,
/// against the daemon's startup root and the configured allowlist.
fn caller_path_refusal(
    state: &AppState,
    raw: &str,
) -> Result<PathBuf, (axum::http::StatusCode, String)> {
    check_caller_path(
        Path::new(raw),
        &state.startup_root,
        &state.allowed_external_dirs,
    )
    .map_err(|e| (axum::http::StatusCode::FORBIDDEN, e))
}

/// The shared DR-1 namespace check as a handler refusal (issue #412): the
/// value is validated BEFORE `resolve_namespace` or any store access, so a
/// malformed caller namespace answers HTTP 400 carrying the typed
/// `ERROR [NAMESPACE]: …` detail instead of reaching the catalog. Callers
/// keep their documented absent-argument default by validating the value
/// that will actually be used; an explicit empty or whitespace-padded value
/// is therefore refused rather than laundered into that default.
fn namespace_refusal(raw: &str) -> Result<(), (axum::http::StatusCode, String)> {
    crate::domain::validate_namespace(raw)
        .map_err(|e| (axum::http::StatusCode::BAD_REQUEST, e.to_string()))
}

/// The shared read-side id check as a handler refusal: a malformed address is
/// answered with HTTP 400 and the typed `ERROR [ID]: …` detail before any
/// namespace resolution or store call. Legacy file-path spellings that older
/// releases persisted remain readable through [`validate_id_for_read`].
fn id_refusal(raw: &str) -> Result<(), (axum::http::StatusCode, String)> {
    crate::domain::validate_id_for_read(raw)
        .map_err(|e| (axum::http::StatusCode::BAD_REQUEST, e.to_string()))
}

async fn handle_ingest(
    State(state): State<AppState>,
    Json(req): Json<IngestReq>,
) -> Result<Json<serde_json::Value>, (axum::http::StatusCode, String)> {
    // Argument syntax first: a malformed namespace costs no path check, walk
    // or store read at all.
    namespace_refusal(&req.namespace)?;
    // The walk reads whatever directory the caller named; the path policy
    // decides whether this daemon may read it at all (Task 2 re-file / J6).
    let dir = caller_path_refusal(&state, &req.dir)?;
    let dir = dir.to_string_lossy().into_owned();
    // The shipped schema, the same one the CLI and the MCP tool use. This route
    // carried its own inline copy declaring rust and nothing else, so the GUI --
    // which is this route's main caller -- built a graph with no Python, Go,
    // TypeScript or Java symbols in it, and no structs or impls even in Rust.
    // Two ingests of one repository produced different graphs depending on which
    // surface asked (bead neurostrata-tad).
    let schema_str = include_str!("schema.json");
    let schema = crate::parser::schema::ParserSchema::load(schema_str)
        .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    // The GUI derives this from the folder name, so it arrives in whatever
    // case the checkout happens to use (bead neurostrata-fld).
    let namespace = crate::server::resolve_namespace(&state.vector_store, &req.namespace).await;

    // The walk belongs to the registry, not to this request: a client that
    // disconnects no longer takes it down half-finished (bead neurostrata-7ej).
    let progress = state
        .ingests
        .run(
            &namespace,
            &dir,
            schema,
            state.embedder.clone(),
            state.vector_store.clone(),
        )
        .await
        .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    // Auto-register the root after successful ingest
    state
        .watch
        .on_ingest_success(&namespace, Path::new(&dir))
        .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    let progress_value = serde_json::to_value(&progress).map_err(|e| {
        (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            format!("failed to serialize ingest progress: {e}"),
        )
    })?;
    Ok(Json(progress_value))
}

#[derive(Deserialize)]
struct IngestScipReq {
    scip_path: String,
    namespace: String,
}

async fn handle_ingest_scip(
    State(state): State<AppState>,
    Json(req): Json<IngestScipReq>,
) -> Result<Json<serde_json::Value>, (axum::http::StatusCode, String)> {
    namespace_refusal(&req.namespace)?;
    let namespace = crate::server::resolve_namespace(&state.vector_store, &req.namespace).await;
    if crate::traits::is_reserved_ingest_destination(&namespace) {
        return Err((
            axum::http::StatusCode::BAD_REQUEST,
            format!(
                "ingest destination uses the reserved internal staging namespace '{}'; choose a different namespace",
                namespace
            ),
        ));
    }
    // Path validation canonicalizes the supplied file and can fail on its own;
    // a reserved destination must be refused before probing the caller's path.
    let scip_file = caller_path_refusal(&state, &req.scip_path)?;
    let report =
        crate::parser::scip::ingest_scip_index(state.vector_store.clone(), &namespace, &scip_file)
            .await
            .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let val = serde_json::to_value(&report).map_err(|e| {
        (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            format!("failed to serialize SCIP report: {e}"),
        )
    })?;
    Ok(Json(val))
}

/// Backup and restore run here rather than in the CLI so they work against a
/// live daemon: the database is single-writer, and the daemon holds that writer.
async fn handle_backup(
    State(state): State<AppState>,
    Json(req): Json<BackupReq>,
) -> Result<String, (axum::http::StatusCode, String)> {
    // The snapshot lands wherever the caller named; the path policy
    // decides whether this daemon may write there (Task 2 re-file / J6).
    let dir = caller_path_refusal(&state, &req.dir)?;
    state
        .vector_store
        .export_database(&dir.to_string_lossy())
        .await
        .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(format!("Backed up to {}", dir.display()))
}

/// R22: export-graph CLI proxy — routes through the daemon when it is
/// healthy, avoiding the lock contention that comes from opening the
/// store directly. The daemon is the store's single writer; the CLI
/// opens a second engine only when no daemon is reachable (offline).
#[derive(serde::Deserialize)]
struct ExportGraphReq {
    target: String,
    exclude_superseded: Option<bool>,
    include_archived: Option<bool>,
    anchor_root: Option<String>,
    source_id: Option<String>,
    /// CLI `--clear`: clean the export-freshness flags before exporting.
    #[serde(default)]
    clear: bool,
}

async fn handle_export_graph(
    State(state): State<AppState>,
    Json(req): Json<ExportGraphReq>,
) -> Result<String, (axum::http::StatusCode, String)> {
    // The graph is written wherever the caller named; the path policy
    // decides whether this daemon may write there, BEFORE any use
    // (Task 2 re-file / J6 — this route postdates the original filing).
    let target = caller_path_refusal(&state, &req.target)?;
    let project_contexts = crate::config::Config::load()
        .map(|c| c.project_contexts)
        .unwrap_or_default();
    let anchor_root = req.anchor_root.as_deref().map(Path::new);
    let anchor_override =
        crate::source_context::scoped_anchor_override(anchor_root, req.source_id.as_deref());

    if req.clear {
        if let Err(e) = crate::events::clear_export_freshness(state.vector_store.as_ref()).await {
            eprintln!("Warning: failed to clear export freshness: {e}");
        }
    }

    let data = state
        .vector_store
        .export_graph(
            !req.exclude_superseded.unwrap_or(false),
            req.include_archived.unwrap_or(false),
            &project_contexts,
            anchor_override.as_ref(),
        )
        .await
        .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    std::fs::write(
        &target,
        serde_json::to_string_pretty(&data)
            .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?,
    )
    .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(format!("Graph exported to {}", target.display()))
}

#[derive(serde::Deserialize)]
struct ImportReq {
    namespace: String,
    from_beads: String,
}
/// The beads migration runs here for the same reason (guinea-pig BUG-5): the
/// import is a store write, and the daemon is the store's single writer. The
/// CLI used to demand a shutdown first -- tearing down the shared daemon that
/// every console was using, which is exactly what pushed an agent toward
/// forcing its own instances.
async fn handle_tasks_import(
    State(state): State<AppState>,
    Json(req): Json<ImportReq>,
) -> Result<String, (axum::http::StatusCode, String)> {
    namespace_refusal(&req.namespace)?;
    // The import reads whatever file the caller named; the path policy
    // decides whether this daemon may read it at all (Task 2 re-file / J6).
    let from_beads = caller_path_refusal(&state, &req.from_beads)?;
    let summary = crate::task::import_beads(
        state.vector_store.clone(),
        state.embedder.clone(),
        &req.namespace,
        &from_beads.to_string_lossy(),
    )
    .await
    .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e))?;
    let summary_json = serde_json::to_string(&summary).map_err(|e| {
        (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            format!("failed to serialize import summary: {e}"),
        )
    })?;
    Ok(summary_json)
}

#[derive(serde::Deserialize)]
struct ReadReq {
    op: String,
    namespace: Option<String>,
}

/// Read-only CLI proxy (guinea-pig BUG-8): `list` and `namespaces` run while
/// the daemon holds the store, through this route, without a second engine ever
/// opening the database. (`doctor` uses /health and /cli/read.)
async fn handle_cli_read(
    State(state): State<AppState>,
    Json(req): Json<ReadReq>,
) -> Result<String, (axum::http::StatusCode, String)> {
    let value = match req.op.as_str() {
        "namespaces" => {
            let namespaces = state
                .vector_store
                .list_namespaces()
                .await
                .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
            serde_json::json!({ "namespaces": namespaces })
        }
        "list" => {
            // No documented absent default exists for this op: validating the
            // value that will be used refuses an omitted namespace along with
            // an explicit empty, whitespace-padded or malformed one.
            let ns = req.namespace.as_deref().unwrap_or_default();
            namespace_refusal(ns)?;
            // Bounded before/after bracket around the row read. When the
            // generation set never settles the pin is omitted: a plain
            // listing still gets rows, doctor refuses to classify unpinned.
            let (rows, pin) = read_rows_with_optional_pin(state.vector_store.as_ref(), ns)
                .await
                .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
            let mut reply = serde_json::json!({ "rows": rows });
            if let Some(active_generations) = pin {
                reply["active_generations"] = serde_json::json!(active_generations);
            }
            reply
        }
        // `root show`: the registry's cached project root for a namespace,
        // matched case-insensitively the way tool calls are.
        "project_root" => {
            let requested = req.namespace.as_deref().unwrap_or_default();
            namespace_refusal(requested)?;
            let ns = crate::server::resolve_namespace(&state.vector_store, requested).await;
            let root = crate::registry::cached_project_root(&state.vector_store, &ns)
                .await
                .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
            serde_json::json!({ "namespace": ns, "project_root": root })
        }
        other => {
            return Err((
                axum::http::StatusCode::BAD_REQUEST,
                format!(
                    "unknown read op '{}': expected 'namespaces', 'list' or 'project_root'",
                    other
                ),
            ));
        }
    };
    Ok(value.to_string())
}

#[derive(serde::Deserialize)]
struct RootReq {
    op: String,
    namespace: String,
    root: String,
}

/// The one registry change `hooks install` and `root set` need from the
/// daemon: set the namespace's cached root. Every file change (the marker,
/// old markers, the user config) stays in the CLI process, which checked the
/// folder before asking; this route only writes the registry row. The root
/// is a caller path, so it passes the same policy as `/ingest` (startup root
/// or `allowed_external_dirs`) and is used in its canonical form.
async fn handle_cli_root(
    State(state): State<AppState>,
    Json(mut req): Json<RootReq>,
) -> Result<String, (axum::http::StatusCode, String)> {
    if std::path::Path::new(&req.root).is_absolute() {
        let root = caller_path_refusal(&state, &req.root)?;
        req.root = dunce::simplified(&root).to_string_lossy().into_owned();
    }
    cli_root_value(&state.vector_store, &state.embedder, &req)
        .await
        .map(|v| v.to_string())
}

async fn cli_root_value(
    store: &Arc<dyn VectorStore>,
    emb: &Arc<dyn Embedder>,
    req: &RootReq,
) -> Result<serde_json::Value, (axum::http::StatusCode, String)> {
    match req.op.as_str() {
        "cache_root" => {
            namespace_refusal(&req.namespace)?;
            let root = std::path::Path::new(&req.root);
            if !root.is_absolute() {
                return Err((
                    axum::http::StatusCode::BAD_REQUEST,
                    format!("root must be an absolute path, got '{}'", req.root),
                ));
            }
            let ns = crate::server::resolve_namespace(store, &req.namespace).await;
            // Only a folder the CLI already marked for this namespace: any
            // other caller path would move the cache away from the marker.
            let marked = crate::root_marker::in_main_checkout(root);
            match crate::root_marker::read_marker(&marked) {
                crate::root_marker::MarkerRead::Valid(cfg)
                    if cfg.namespace.eq_ignore_ascii_case(&ns) => {}
                _ => {
                    return Err((
                        axum::http::StatusCode::BAD_REQUEST,
                        format!(
                            "{} holds no project marker for '{ns}'; write the marker first (`neurostrata-mcp root set` or `hooks install`)",
                            marked.display()
                        ),
                    ));
                }
            }
            let ok = crate::registry::set_project_root(store, Some(emb), &ns, root).await;
            Ok(serde_json::json!({ "ok": ok, "namespace": ns }))
        }
        other => Err((
            axum::http::StatusCode::BAD_REQUEST,
            format!("unknown root op '{other}': expected 'cache_root'"),
        )),
    }
}

/// How long to wait after a checkpoint that could not get its quiet moment.
/// Short at first, because the window can open as soon as one query finishes,
/// and capped so a lull is never missed by much.
fn checkpoint_backoff(failures: u32) -> std::time::Duration {
    let secs = 1u64 << failures.min(5);
    std::time::Duration::from_secs(secs.min(30))
}

/// Why the daemon is stopping, which decides how long its final checkpoint may
/// keep retrying.
#[derive(Clone, Copy, Debug, PartialEq)]
enum ShutdownCause {
    /// Windows kills the process roughly five seconds after this, whatever it
    /// is doing. The runtime only constructs it from the Windows console-close
    /// signal; on non-Windows prod builds the variant (and its budget arms)
    /// are compiled out, and it exists there only for the budget tests.
    #[cfg(any(windows, test))]
    ConsoleClosing,
    /// Everything else: /shutdown, Ctrl-C, SIGTERM. Nothing outside is counting
    /// down, so it can wait out a busy engine.
    Requested,
}

fn final_checkpoint_budget(cause: ShutdownCause) -> std::time::Duration {
    match cause {
        #[cfg(any(windows, test))]
        ShutdownCause::ConsoleClosing => std::time::Duration::from_secs(4),
        ShutdownCause::Requested => std::time::Duration::from_secs(60),
    }
}

/// How long a stopping daemon waits for a running ingest to finish. A closing
/// console leaves no time for one. Anything else waits, because stopping
/// mid-walk leaves the namespace cleared and only partly rebuilt.
fn ingest_wait_budget(cause: ShutdownCause) -> std::time::Duration {
    match cause {
        #[cfg(any(windows, test))]
        ShutdownCause::ConsoleClosing => std::time::Duration::ZERO,
        ShutdownCause::Requested => std::time::Duration::from_secs(300),
    }
}

async fn handle_delete(
    State(state): State<AppState>,
    Json(req): Json<DeleteReq>,
) -> Result<&'static str, (axum::http::StatusCode, String)> {
    // Answer with what the engine said. A bare 500 cost an afternoon here: a
    // caller could not tell a write conflict from a missing id, and neither
    // could the log (bead neurostrata-3fi.6.5).
    namespace_refusal(&req.namespace)?;
    // Syntax first, then ownership: neither a malformed id nor a foreign
    // prefix may reach resolve_namespace or the store's delete.
    id_refusal(&req.id)?;
    let namespace = crate::server::resolve_namespace(&state.vector_store, &req.namespace).await;
    if let Err(e) = crate::domain::validate_id_for_namespace(&req.id, &namespace) {
        return Err((axum::http::StatusCode::BAD_REQUEST, e.to_string()));
    }
    state
        .vector_store
        .delete(&namespace, &req.id)
        .await
        .map_err(|e| {
            eprintln!("delete of {} in {} failed: {}", req.id, req.namespace, e);
            (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
        })?;
    Ok("OK")
}

/// POST /memory/archive -- the HTTP face of `neurostrata_archive_memory`.
///
/// Deliberately a delegation rather than a second implementation: the handler
/// merges the tombstone into the row's metadata and emits `Archived`, and a
/// copy of that here would be free to drift from the tool surface on exactly
/// the fields an audit trail depends on.
///
/// The verdict is the status code, and the sentence is still the body: the
/// handler returns an `ArchiveOutcome`, this is the one place that reads a
/// variant and picks the code, so there is no second, driftable reading of the
/// same sentence in the route.
///
/// It was always a 200 once, and that made a refused archive indistinguishable
/// from a performed one to `curl -f` and `reqwest::error_for_status()` alike --
/// a mutating endpoint reporting success for a row it did not touch.
async fn handle_memory_archive(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Json(req): Json<ArchiveReq>,
) -> (axum::http::StatusCode, String) {
    // The handler gates writes on the access list, so it must run as the
    // request's principal, not the daemon process's default one.
    let principal = request_authenticated_principal(&headers);
    let outcome = crate::server::with_authenticated_principal(
        &principal,
        crate::handlers::archive_memory::archive_memory(
            serde_json::json!({ "namespace": req.namespace, "id": req.id }),
            state.vector_store.clone(),
            state.bus.clone(),
        ),
    )
    .await;
    let status = match &outcome {
        crate::handlers::archive_memory::ArchiveOutcome::Archived { .. } => {
            axum::http::StatusCode::OK
        }
        crate::handlers::archive_memory::ArchiveOutcome::NotFound { .. } => {
            axum::http::StatusCode::NOT_FOUND
        }
        crate::handlers::archive_memory::ArchiveOutcome::Invalid(_) => {
            axum::http::StatusCode::BAD_REQUEST
        }
        crate::handlers::archive_memory::ArchiveOutcome::Failed(_) => {
            axum::http::StatusCode::INTERNAL_SERVER_ERROR
        }
    };
    (status, outcome.to_string())
}

async fn handle_edit(
    State(state): State<AppState>,
    Json(req): Json<EditReq>,
) -> Result<&'static str, (axum::http::StatusCode, String)> {
    // The operator's repair path: an in-place rewrite that keeps the id and
    // keeps no history. Agents get neurostrata_supersede_memory instead, which
    // is additive. Editing stays here, behind a human, because it destroys.
    // Both addresses are checked before either resolution reaches the catalog,
    // so a malformed new namespace cannot leave the old one resolved.
    namespace_refusal(&req.old_namespace)?;
    namespace_refusal(&req.new_namespace)?;
    // The id belongs to the old namespace and is checked before either
    // resolution reaches the catalog.
    id_refusal(&req.id)?;
    let old_namespace =
        crate::server::resolve_namespace(&state.vector_store, &req.old_namespace).await;
    if let Err(e) = crate::domain::validate_id_for_namespace(&req.id, &old_namespace) {
        return Err((axum::http::StatusCode::BAD_REQUEST, e.to_string()));
    }
    let new_namespace =
        crate::server::resolve_namespace(&state.vector_store, &req.new_namespace).await;
    match crate::server::edit_memory(
        &*state.vector_store,
        &*state.embedder,
        &old_namespace,
        &req.id,
        &new_namespace,
        &req.content,
        &req.location,
    )
    .await
    {
        Ok(crate::server::EditOutcome::Edited) => Ok("OK"),
        Ok(crate::server::EditOutcome::NotFound) => Err((
            axum::http::StatusCode::NOT_FOUND,
            "Memory not found".to_string(),
        )),
        // The next ingest of that namespace would overwrite the edit.
        Ok(crate::server::EditOutcome::Ingested) => Err((
            axum::http::StatusCode::CONFLICT,
            "The next ingest of that namespace would overwrite the edit".to_string(),
        )),
        Err(e) => {
            eprintln!("edit of {} in {} failed: {}", req.id, old_namespace, e);
            Err((
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                format!("edit of {} in {} failed: {}", req.id, old_namespace, e),
            ))
        }
    }
}

#[derive(serde::Deserialize)]
struct SetMetadataReq {
    namespace: String,
    id: String,
    metadata: serde_json::Value,
}

async fn handle_set_metadata(
    State(state): State<AppState>,
    Json(req): Json<SetMetadataReq>,
) -> Result<&'static str, (axum::http::StatusCode, String)> {
    namespace_refusal(&req.namespace)?;
    id_refusal(&req.id)?;
    let namespace = crate::server::resolve_namespace(&state.vector_store, &req.namespace).await;
    if let Err(e) = crate::domain::validate_id_for_namespace(&req.id, &namespace) {
        return Err((axum::http::StatusCode::BAD_REQUEST, e.to_string()));
    }
    // The daemon is bearer-authenticated per user, so its caller is the local
    // operator: the same admin default the CLI uses.
    match crate::server::set_metadata(
        &*state.vector_store,
        &namespace,
        &req.id,
        req.metadata,
        "admin",
    )
    .await
    {
        Ok(crate::server::MetadataOutcome::Updated) => Ok("OK"),
        Ok(crate::server::MetadataOutcome::NotFound) => Err((
            axum::http::StatusCode::NOT_FOUND,
            "Memory not found".to_string(),
        )),
        Ok(crate::server::MetadataOutcome::Ingested) => Err((
            axum::http::StatusCode::CONFLICT,
            "The next ingest of that namespace would overwrite the metadata".to_string(),
        )),
        Err(e) => {
            eprintln!("set-metadata of {} in {} failed: {}", req.id, namespace, e);
            Err((
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                format!("set-metadata of {} in {} failed: {}", req.id, namespace, e),
            ))
        }
    }
}

/// The largest JSON-RPC envelope `/mcp` will deserialize. Axum's `Json`
/// extractor already caps the body at 2 MiB; restating the cap here makes
/// the bound explicit at the deserialization boundary so a caller cannot
/// drive unbounded allocation through `from_value` (CodeQL alert 21).
const MAX_MCP_ENVELOPE_BYTES: usize = 2 * 1024 * 1024;
/// Maximum `{`/`[` nesting accepted before typed deserialization; the bound is
/// restated here because serde_json's own recursion limit is an internal
/// default the standard parse entry points do not expose to callers (mirrors
/// the guard's `MAX_JSON_NESTING_DEPTH`).
const MAX_MCP_JSON_NESTING_DEPTH: usize = 32;

/// Validate the *shape* of caller-supplied JSON before typed deserialization.
///
/// `from_value::<JsonRpcRequest>` trusts the object's fields and allocates a
/// `String` for `jsonrpc` and `method` and a `Value` for `params`. Checking the
/// envelope first -- object only, exact version, bounded method and id,
/// object/array params within a byte budget -- rejects hostile shapes before
/// any of those allocations happen. Pure and side-effect free so it is
/// unit-testable without a running daemon.
///
/// JSON-RPC 2.0 permits additional request-object members; the typed request
/// ignores unknown keys, so they must not turn a valid call into Invalid
/// Request. Every value still stays under the envelope byte budget, and the
/// whole body is capped again at the HTTP boundary.
fn valid_mcp_envelope(value: &serde_json::Value) -> bool {
    let Some(envelope) = value.as_object() else {
        return false;
    };
    if envelope.values().any(|member| {
        serde_json::to_string(member)
            .map(|encoded| encoded.len() > MAX_MCP_ENVELOPE_BYTES)
            .unwrap_or(true)
    }) {
        return false;
    }
    if envelope.get("jsonrpc").and_then(|v| v.as_str()) != Some("2.0") {
        return false;
    }
    let Some(method) = envelope.get("method").and_then(|v| v.as_str()) else {
        return false;
    };
    if method.is_empty() || method.len() > 256 {
        return false;
    }
    if let Some(id) = envelope.get("id") {
        match id {
            serde_json::Value::Null | serde_json::Value::Number(_) => {}
            serde_json::Value::String(s) if s.len() <= 256 => {}
            _ => return false,
        }
    }
    if let Some(params) = envelope.get("params") {
        if !params.is_object() && !params.is_array() {
            return false;
        }
        let size = serde_json::to_string(params)
            .map(|encoded| encoded.len())
            .unwrap_or(usize::MAX);
        if size > MAX_MCP_ENVELOPE_BYTES {
            return false;
        }
    }
    true
}

/// The JSON-RPC 2.0 "Invalid Request" reply shared by every refused envelope.
fn invalid_mcp_request_response() -> axum::response::Response {
    axum::response::IntoResponse::into_response(Json(
        serde_json::json!({"jsonrpc": "2.0", "error": {"code": -32600, "message": "Invalid Request"}}),
    ))
}

/// The JSON nesting depth of a value: a container counts one level over its
/// deepest child, a primitive zero. The bound the typed deserializer may walk.
fn json_nesting_depth(value: &serde_json::Value) -> usize {
    match value {
        serde_json::Value::Object(map) => {
            map.values().map(json_nesting_depth).max().unwrap_or(0) + 1
        }
        serde_json::Value::Array(items) => {
            items.iter().map(json_nesting_depth).max().unwrap_or(0) + 1
        }
        _ => 0,
    }
}

/// The typed JSON-RPC request behind a caller envelope that passed admission,
/// or `None` to answer "Invalid Request". Admission mirrors the guard's
/// `validated_json_object` discipline -- bounded size, bounded nesting, typed
/// shape checks -- and only then parses through the streaming deserializer, so
/// the typed request is never built from an unbounded or unverified envelope
/// (CodeQL alert 21).
fn validated_mcp_request(value: &serde_json::Value) -> Option<crate::server::JsonRpcRequest> {
    let encoded = serde_json::to_string(value).ok()?;
    if encoded.len() > MAX_MCP_ENVELOPE_BYTES {
        return None;
    }
    if json_nesting_depth(value) > MAX_MCP_JSON_NESTING_DEPTH {
        return None;
    }
    let mut de = serde_json::Deserializer::from_str(&encoded);
    let parsed = serde_json::Value::deserialize(&mut de).ok()?;
    if !valid_mcp_envelope(&parsed) {
        return None;
    }
    serde_json::from_value::<crate::server::JsonRpcRequest>(parsed).ok()
}

tokio::task_local! {
    /// Present only while a request runs under `auth_middleware` after its
    /// bearer token authenticated and its base principal is `admin`.
    static AUTHENTICATED_ADMIN_TRANSPORT: ();
}

fn in_authenticated_admin_transport() -> bool {
    AUTHENTICATED_ADMIN_TRANSPORT.try_with(|_| ()).is_ok()
}

#[cfg(test)]
fn as_authenticated_admin_transport<R>(f: impl FnOnce() -> R) -> R {
    AUTHENTICATED_ADMIN_TRANSPORT.sync_scope((), f)
}

#[cfg(test)]
pub(crate) fn with_authenticated_admin_transport<F>(
    future: F,
) -> impl std::future::Future<Output = F::Output>
where
    F: std::future::Future + 'static,
{
    // Box the wrapped handler future so the test helper's state stays small;
    // these handlers are large enough that an extra inline layer overflows the
    // default current-thread test stack in debug builds.
    AUTHENTICATED_ADMIN_TRANSPORT.scope((), Box::pin(future))
}

pub(crate) fn request_authenticated_principal(headers: &axum::http::HeaderMap) -> String {
    let base = crate::rebac::current_authenticated_principal();
    let requested = headers
        .get("x-neurostrata-principal")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    // Delegation is trusted only from a request that passed bearer auth as an
    // admin base, never merely because the principal string equals "admin".
    match requested {
        Some(v) if base == "admin" && in_authenticated_admin_transport() => v.to_string(),
        _ => base,
    }
}

// Handle a single MCP JSON-RPC line
async fn handle_mcp(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Json(request): Json<serde_json::Value>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    // Validate before the typed parse: the extractor produced caller-controlled
    // JSON, and typed deserialization is where the allocations happen.
    if let Some(rpc_req) = validated_mcp_request(&request) {
        // JSON-RPC 2.0: a notification (no `id`) is never answered. 202 with an
        // empty body, as MCP's HTTP transport answers one; the stdio proxy
        // writes nothing for an empty body.
        let is_notification = rpc_req.id.is_none();
        let principal = request_authenticated_principal(&headers);
        let response = crate::server::process_mcp_request_with_watch_and_principal(
            rpc_req,
            state.embedder.clone(),
            state.vector_store.clone(),
            state.ingests.clone(),
            state.deduplication_checker.clone(),
            state.bus.clone(),
            Some(state.watch.clone()),
            state.delivered.clone(),
            principal,
        )
        .await;
        if is_notification {
            return axum::http::StatusCode::ACCEPTED.into_response();
        }
        Json(response).into_response()
    } else {
        invalid_mcp_request_response()
    }
}

/// Resolves when the daemon should stop: an explicit POST /shutdown, Ctrl-C, or
/// the OS asking us to go away. On Windows a console close gives roughly five
/// seconds before the process is killed regardless, so the checkpoint that
/// follows has to be quick.
async fn shutdown_signal(rx: oneshot::Receiver<()>) -> ShutdownCause {
    let ctrl_c = async {
        if let Err(e) = tokio::signal::ctrl_c().await {
            tracing::warn!("ctrl_c signal listener failed: {e}");
        }
        crate::util::stderr_line(format_args!("Received Ctrl-C, shutting down."));
    };

    #[cfg(windows)]
    let os_signal = async {
        let mut close = match tokio::signal::windows::ctrl_close() {
            Ok(s) => s,
            Err(_) => {
                tracing::warn!(
                    "signal registration failed: could not register shutdown signal listener"
                );
                return std::future::pending::<ShutdownCause>().await;
            }
        };
        let mut shutdown = match tokio::signal::windows::ctrl_shutdown() {
            Ok(s) => s,
            Err(_) => {
                tracing::warn!(
                    "signal registration failed: could not register shutdown signal listener"
                );
                return std::future::pending::<ShutdownCause>().await;
            }
        };
        tokio::select! {
            _ = close.recv() => crate::util::stderr_line(format_args!("Console is closing, shutting down.")),
            _ = shutdown.recv() => crate::util::stderr_line(format_args!("System is shutting down.")),
        }
        ShutdownCause::ConsoleClosing
    };

    #[cfg(unix)]
    let os_signal = async {
        let mut term =
            match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
                Ok(s) => s,
                Err(_) => {
                    tracing::warn!(
                        "signal registration failed: could not register shutdown signal listener"
                    );
                    return std::future::pending::<ShutdownCause>().await;
                }
            };
        term.recv().await;
        crate::util::stderr_line(format_args!("Received SIGTERM, shutting down."));
        ShutdownCause::Requested
    };

    tokio::select! {
        _ = ctrl_c => ShutdownCause::Requested,
        cause = os_signal => cause,
        _ = rx => {
            crate::util::stderr_line(format_args!("Shutdown requested over HTTP."));
            ShutdownCause::Requested
        }
    }
}

/// Build identity of the daemon answering. `neurostrata-mcp status` compares
/// it against the installed binary and refuses to call a mismatch "healthy" --
/// a daemon older than this route cannot be the build on disk, and its tools
/// and schemas belong to whatever it was started from.
async fn handle_info(State(state): State<AppState>) -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "version": state.build.version,
        "exe_hash": state.build.exe_hash,
        "exe_len": state.build.exe_len,
        "pid": state.build.pid,
        "started_at": state.build.started_at,
        // R26: surface the sandbox image and probe so operators can see the
        // security posture of this daemon at a glance.
        "sandbox_image": crate::guard::sandbox::SANDBOX_IMAGE,
        "sandbox_available": crate::guard::sandbox::probe_podman_available(),
    }))
}

/// POST /bus/metrics -- the thalamic bus as it stands at this instant.
///
/// The body is `BusMetrics` itself; the bus counts every pulse it accepted,
/// dropped, or lost a subscriber to, so an operator watching a write storm can
/// tell "the bus is keeping up" from "the queue is full" without reading the
/// daemon's log. Deliberately inert: it reads atomics and takes two short
/// locks, and never touches the store, so a daemon wedged in the database can
/// still answer it.
///
/// Serialized by the handler `neurostrata-mcp bus-metrics` calls, so the route
/// and the CLI cannot report different buses; the content type is set by hand
/// because the shared handler returns a `String`.
async fn handle_bus_metrics(State(state): State<AppState>) -> impl axum::response::IntoResponse {
    (
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        crate::handlers::bus_metrics::handle_bus_metrics(state.bus.clone()).await,
    )
}

async fn handle_shutdown(State(state): State<AppState>) -> &'static str {
    // A second caller finds None here; stopping twice is not an error. The
    // mutex is poison-tolerant so a panicked holder cannot wedge /shutdown.
    let sender = state
        .shutdown
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take();
    match sender {
        Some(tx) => {
            if tx.send(()).is_err() {
                tracing::debug!("shutdown oneshot receiver already dropped");
            }
            "Shutting down"
        }
        None => "Already shutting down",
    }
}

async fn handle_validate(
    State(state): State<AppState>,
    Json(request): Json<crate::guard::ValidateRequest>,
) -> Result<Json<crate::guard::ValidateResponse>, (axum::http::StatusCode, String)> {
    // The caller's identity is genuinely consumed, not just carried: trace it
    // so every verdict can be tied back to the requesting agent.
    tracing::debug!(
        orchestrator_id = %request.orchestrator_id,
        action_type = %request.action_type,
        "validating guard action"
    );

    // Use sandbox if podman is available (R26: probe, never assume)
    let use_sandbox = crate::guard::sandbox::probe_podman_available();

    let (verdict, rule_ids) = state
        .guard_validator
        .validate(
            &request.action_type,
            &request.payload,
            &request.cwd,
            use_sandbox,
        )
        .await;

    Ok(Json(crate::guard::ValidateResponse {
        trace_id: request.trace_id,
        verdict,
        rule_ids_triggered: rule_ids,
    }))
}

#[derive(Deserialize)]
struct TaskGateReq {
    namespace: String,
    /// Strict only marks the run in the log; the verdict never changes with
    /// it, because one gate serves MCP, CLI, and the hook (section 4).
    #[serde(default)]
    strict: bool,
    /// Caller-supplied Git identity; absent keeps the legacy global verdict.
    #[serde(default)]
    scope: Option<crate::task::gate::GateScope>,
}

/// POST /tasks/gate -- what the pre-push hook sees (section 4).
///
/// Metadata-only by construction: the same `gate::run` the MCP validate tool
/// and the CLI use, one `list` scan, no embedder -- so it answers inside a
/// `git push`. Returns `{ok, violations}`; if the tasks cannot be listed at
/// all that is a 500, because a gate that cannot see the work must never
/// report it clean.
async fn handle_tasks_gate(
    State(state): State<AppState>,
    Json(req): Json<TaskGateReq>,
) -> Result<Json<serde_json::Value>, (axum::http::StatusCode, String)> {
    namespace_refusal(&req.namespace)?;
    let namespace = crate::server::resolve_namespace(&state.vector_store, &req.namespace).await;
    let report = crate::task::gate::run_scoped(&state.vector_store, &namespace, req.scope.as_ref())
        .await
        .map_err(|e| {
            eprintln!("[neurostrata:gate] gate for '{}' failed: {}", namespace, e);
            (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e)
        })?;
    if req.strict && !report.ok() {
        eprintln!(
            "[neurostrata:gate] strict: {} violation(s) block the push in '{}'",
            report.violations.len(),
            namespace
        );
    }
    Ok(Json(report.gate_json()))
}

/// Watch composition root HTTP parity shims (Task 4)
async fn handle_ingest_watch_status(
    State(state): State<AppState>,
    Query(query): Query<crate::ingest_watch::WatchStatusQuery>,
) -> Result<Json<crate::ingest_watch::WatchStatusReport>, (axum::http::StatusCode, String)> {
    if let Some(namespace) = query.namespace.as_deref() {
        namespace_refusal(namespace)?;
    }
    let report = state.watch.status(query.namespace.as_deref());
    Ok(Json(report))
}

async fn handle_ingest_watch_unwatch(
    State(state): State<AppState>,
    Json(req): Json<crate::ingest_watch::WatchUnwatchReq>,
) -> Result<Json<serde_json::Value>, (axum::http::StatusCode, String)> {
    namespace_refusal(&req.namespace)?;
    // The J6 path policy follows argument syntax, so an outside path is 403
    // (not an opaque 500), and the resolved canonical path is what the core
    // unregisters.
    let canonical = caller_path_refusal(&state, &req.dir_path)?;
    let removed = state
        .watch
        .unregister(&req.namespace, &canonical)
        .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(serde_json::json!({
        "removed": removed,
        "namespace": req.namespace,
        "canonical_path": canonical.to_string_lossy().to_string(),
    })))
}

async fn handle_http_sparql(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Json(req): Json<serde_json::Value>,
) -> axum::response::Response {
    // Validate the whole namespace argument before either SPARQL branch: a
    // present non-string is a typed refusal, not the documented default. An
    // absent argument stays the shared handler's default.
    if let Err(e) = crate::domain::optional_namespace_arg(&req, "NeuroStrata") {
        return axum::response::IntoResponse::into_response((
            axum::http::StatusCode::BAD_REQUEST,
            [(axum::http::header::CONTENT_TYPE, "application/json")],
            serde_json::json!({ "ok": false, "error": e.to_string() }).to_string(),
        ));
    }
    // `{"federated": true}` names this daemon as a remote SPARQL peer: route
    // to the federation handler on the underlying LadybugStore. Security per
    // deployment: served-host/namespace allowlists and peers come from env,
    // and everything outside the allowlists is denied.
    if req
        .get("federated")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        let config = crate::rdf::federation::FederationConfig {
            served_namespaces: env_csv("NEUROSTRATA_SPARQL_SERVED_NAMESPACES"),
            served_hosts: env_csv("NEUROSTRATA_SPARQL_SERVED_HOSTS"),
            service_peers: env_peers("NEUROSTRATA_SPARQL_SERVICE_PEERS"),
            ..Default::default()
        };
        let report = match (
            crate::traits::VectorStore::as_any(state.vector_store.as_ref())
                .downcast_ref::<crate::store::ladybug::LadybugStore>(),
            req.get("query").and_then(|v| v.as_str()),
            req.get("namespace").and_then(|v| v.as_str()),
        ) {
            (Some(ladybug), Some(query_str), Some(namespace)) => {
                let host = headers
                    .get(axum::http::header::HOST)
                    .and_then(|h| h.to_str().ok())
                    .map(std::borrow::ToOwned::to_owned);
                crate::rdf::federation::handle_remote_sparql_request(
                    query_str,
                    namespace,
                    host.as_deref(),
                    headers
                        .get(axum::http::header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok()),
                    &config,
                    ladybug,
                )
                .await
            }
            (None, _, _) | (_, None, _) | (_, _, None) => {
                Err(crate::rdf::federation::FederationError::Denied(
                    "federated query requires a LadybugStore backend, a query, and a namespace"
                        .into(),
                ))
            }
        };
        let body = match report {
            Ok(r) => serde_json::json!({
                "ok": true,
                "body": r.body,
                "solution_count": r.solution_count,
                "truncated": r.truncated,
                "timed_out": r.timed_out,
                "warnings": r.warnings,
            }),
            Err(e) => crate::rdf::federation::federation_error_reply(&e),
        };
        return axum::response::IntoResponse::into_response((
            [(axum::http::header::CONTENT_TYPE, "application/json")],
            body.to_string(),
        ));
    }
    // The local query keeps only rows the request principal may read, so it
    // runs under that principal, as /chat/ask does.
    let principal = request_authenticated_principal(&headers);
    let body = crate::server::with_authenticated_principal(
        &principal,
        crate::server::handle_sparql_query(&req, state.vector_store.clone()),
    )
    .await;
    axum::response::IntoResponse::into_response((
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        body,
    ))
}

fn env_csv(name: &str) -> Vec<String> {
    std::env::var(name)
        .map(|v| {
            v.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// `url,namespace,token_env;url,namespace,token_env` — outbound SERVICE peers.
fn env_peers(name: &str) -> Vec<crate::rdf::federation::SparqlServicePeer> {
    std::env::var(name)
        .map(|v| {
            v.split(';')
                .filter(|p| !p.trim().is_empty())
                .map(|p| {
                    let segs: Vec<&str> = p.split(',').map(str::trim).collect();
                    crate::rdf::federation::SparqlServicePeer {
                        endpoint_url: segs.first().unwrap_or(&"").to_string(),
                        remote_namespace: segs.get(1).unwrap_or(&"").to_string(),
                        bearer_token_env: segs.get(2).unwrap_or(&"").to_string(),
                    }
                })
                .filter(|p| !p.endpoint_url.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

async fn handle_http_graphql(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Json(req): Json<serde_json::Value>,
) -> impl axum::response::IntoResponse {
    let principal = request_authenticated_principal(&headers);
    let body =
        crate::server::handle_graphql_query_with_auth(&req, &principal, state.vector_store.clone())
            .await;
    (
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        body,
    )
}

async fn handle_http_chat_ask(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Json(req): Json<serde_json::Value>,
) -> impl axum::response::IntoResponse {
    let principal = request_authenticated_principal(&headers);
    let body = crate::server::with_authenticated_principal(
        &principal,
        crate::server::handle_chat_ask(&req, state.embedder.clone(), state.vector_store.clone()),
    )
    .await;
    (
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        body,
    )
}

async fn handle_http_storage_status(
    State(state): State<AppState>,
) -> impl axum::response::IntoResponse {
    let body = crate::server::handle_storage_status(state.vector_store.clone()).await;
    (
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        body,
    )
}

async fn handle_http_action(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Json(req): Json<serde_json::Value>,
) -> impl axum::response::IntoResponse {
    let principal = request_authenticated_principal(&headers);
    let body = crate::server::handle_action_with_auth(
        &req,
        &principal,
        state.embedder.clone(),
        state.vector_store.clone(),
    )
    .await;
    (
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        body,
    )
}

async fn handle_http_data_connector(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Json(req): Json<serde_json::Value>,
) -> (
    axum::http::StatusCode,
    [(axum::http::header::HeaderName, &'static str); 1],
    String,
) {
    // The namespace defaults to the documented `global`; validate the value
    // that will be used before any connector or store access. A present
    // non-string is refused here, never laundered into the default.
    if let Err(e) = crate::domain::optional_namespace_arg(&req, "global") {
        let detail = match req.get("namespace").and_then(|v| v.as_str()) {
            Some(s) if s.trim().is_empty() => {
                "ERROR [NAMESPACE]: namespace must not be blank".to_string()
            }
            Some(s) if s.trim() != s => {
                "ERROR [NAMESPACE]: namespace must not have leading or trailing whitespace"
                    .to_string()
            }
            _ => e.to_string(),
        };
        return (
            axum::http::StatusCode::BAD_REQUEST,
            [(axum::http::header::CONTENT_TYPE, "application/json")],
            serde_json::json!({ "ok": false, "error": detail }).to_string(),
        );
    }
    let authenticated = request_authenticated_principal(&headers);
    let body = crate::server::handle_data_connector_with_auth(
        &req,
        &authenticated,
        state.vector_store.clone(),
        state.bus.clone(),
    )
    .await;
    (
        axum::http::StatusCode::OK,
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        body,
    )
}

/// `/vault-sync` — Vault-LD bidirectional Markdown sync. The caller's
/// `vault_path` (and `output_dir`, when named) are validated through
/// [`check_caller_path`] against the daemon's startup root and the
/// configured allowlist BEFORE any filesystem access (Task 2 re-file / J6).
async fn handle_http_vault_sync(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Json(req): Json<serde_json::Value>,
) -> Result<
    ([(axum::http::header::HeaderName, &'static str); 1], String),
    (axum::http::StatusCode, String),
> {
    // The namespace defaults to the documented `NeuroStrata`; validate the
    // value that will be used before the sync opens the store. A present
    // non-string is refused, not defaulted.
    if let Err(e) = crate::domain::optional_namespace_arg(&req, "NeuroStrata") {
        return Err((axum::http::StatusCode::BAD_REQUEST, e.to_string()));
    }
    let vault_path = req
        .get("vault_path")
        .and_then(|v| v.as_str())
        .unwrap_or(".")
        .to_string();
    let _ = caller_path_refusal(&state, &vault_path)?;
    if let Some(output_dir) = req.get("output_dir").and_then(|v| v.as_str()) {
        let _ = caller_path_refusal(&state, output_dir)?;
    }
    let authenticated = request_authenticated_principal(&headers);
    let body = crate::vault_ld::vault_sync::handle_vault_sync_with_auth(
        &req,
        &authenticated,
        state.vector_store.clone(),
        state.embedder.clone(),
        Some(state.startup_root.clone()),
        Some(state.allowed_external_dirs.clone()),
    )
    .await;
    Ok((
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        body,
    ))
}

/// `POST /mesh/realtime` — start a real-time NeuroMesh node (`up`), join one
/// from an invite token (`join_token`), or report peer status (`peers`).
/// `nats_url` needs the `nats-mesh` build feature; an explicit `base_root`
/// passes the daemon's caller-path policy before any filesystem access.
async fn handle_http_mesh_realtime(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Json(req): Json<serde_json::Value>,
) -> (
    axum::http::StatusCode,
    [(axum::http::header::HeaderName, &'static str); 1],
    String,
) {
    type Reply = (
        axum::http::StatusCode,
        [(axum::http::header::HeaderName, &'static str); 1],
        String,
    );
    let bad = |status: axum::http::StatusCode, msg: String| -> Reply {
        (
            status,
            [(axum::http::header::CONTENT_TYPE, "application/json")],
            serde_json::json!({ "ok": false, "error": msg }).to_string(),
        )
    };
    let ok = |body: serde_json::Value| -> Reply {
        (
            axum::http::StatusCode::OK,
            [(axum::http::header::CONTENT_TYPE, "application/json")],
            body.to_string(),
        )
    };
    let action = req
        .get("action")
        .and_then(|v| v.as_str())
        .unwrap_or("peers");
    if let Some(url) = req.get("nats_url").and_then(|v| v.as_str()) {
        if !cfg!(feature = "nats-mesh") {
            return bad(
                axum::http::StatusCode::BAD_REQUEST,
                format!("nats_url requires the nats-mesh feature ({url})"),
            );
        }
    }
    let base_root = match req.get("base_root").and_then(|v| v.as_str()) {
        Some(raw) => match caller_path_refusal(&state, raw) {
            Ok(path) => path,
            Err((status, why)) => return bad(status, why),
        },
        None => crate::synaptic_mesh::conventional_base_root(),
    };
    let node_id = req
        .get("node_id")
        .and_then(|v| v.as_str())
        .map(String::from)
        .unwrap_or_else(crate::synaptic_mesh::resolve_node_id);
    let store = Some((state.vector_store.clone(), state.embedder.clone()));
    let authenticated = request_authenticated_principal(&headers);
    let effective = crate::rebac::resolve_principal(
        &authenticated,
        req.get("principal").and_then(|v| v.as_str()),
    );
    if matches!(action, "up" | "join_token") && effective != "admin" {
        return bad(
            axum::http::StatusCode::FORBIDDEN,
            format!(
                "forbidden -- mesh '{action}' requires the admin principal (caller: {effective})"
            ),
        );
    }
    match action {
        "peers" => {
            let node = state
                .mesh_nodes
                .lock()
                .ok()
                .and_then(|m| m.get(&base_root).cloned());
            let status = node
                .as_ref()
                .map(|n| n.reactor.transport_status())
                .unwrap_or_default();
            ok(serde_json::json!({
                "ok": true,
                "action": "peers",
                "principal": effective,
                "status_line": status.format_status_line(&node_id),
                "peers_connected": status.peers_connected,
                "outbox_pending": status.outbox_pending,
                "conflicts_unresolved": status.conflicts_unresolved,
                "active_leases": status.active_leases,
                "frames_rejected": status.frames_rejected,
                "running": node.is_some(),
            }))
        }
        "up" => {
            let name = req
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("default")
                .to_string();
            let bind = req
                .get("bind")
                .and_then(|v| v.as_str())
                .unwrap_or("127.0.0.1:34345")
                .to_string();
            let nats_url = req
                .get("nats_url")
                .and_then(|v| v.as_str())
                .map(String::from);
            let mesh_id = req
                .get("mesh_id")
                .and_then(|v| v.as_str())
                .map(String::from)
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            let epoch = req.get("epoch").and_then(|v| v.as_u64()).unwrap_or(1);
            let base_root_owned = base_root.clone();
            let node_id_owned = node_id.clone();
            let start = async move {
                crate::synaptic_mesh::daemon_mesh_up_at(
                    &base_root_owned,
                    &bind,
                    nats_url.as_deref(),
                    &name,
                    mesh_id,
                    epoch,
                    &node_id_owned,
                    store,
                )
                .await
            };
            match spawn_on_mesh_runtime_await(start).await {
                Ok((node, token)) => {
                    if let Ok(mut map) = state.mesh_nodes.lock() {
                        map.insert(base_root.clone(), node.clone());
                    }
                    ok(serde_json::json!({
                        "ok": true,
                        "action": "up",
                        "principal": effective,
                        "mesh_id": node.mesh_id,
                        "bind": node.bind_addr.to_string(),
                        "node_did": node.node_did,
                        "base_root": base_root.display().to_string(),
                        "token": token,
                    }))
                }
                Err(e) => bad(axum::http::StatusCode::INTERNAL_SERVER_ERROR, e),
            }
        }
        "join_token" => {
            let token = match req.get("token").and_then(|v| v.as_str()) {
                Some(t) if !t.trim().is_empty() => t.to_string(),
                _ => {
                    return bad(
                        axum::http::StatusCode::BAD_REQUEST,
                        "join_token requires a non-empty token".to_string(),
                    )
                }
            };
            let base_root_owned = base_root.clone();
            let start = async move {
                crate::synaptic_mesh::daemon_mesh_join_token_at(token, &base_root_owned, store)
                    .await
            };
            match spawn_on_mesh_runtime_await(start).await {
                Ok(node) => {
                    if let Ok(mut map) = state.mesh_nodes.lock() {
                        map.insert(base_root.clone(), node.clone());
                    }
                    ok(serde_json::json!({
                        "ok": true,
                        "action": "join_token",
                        "principal": effective,
                        "mesh_id": node.mesh_id,
                        "bind": node.bind_addr.to_string(),
                        "node_did": node.node_did,
                        "base_root": base_root.display().to_string(),
                    }))
                }
                Err(e) => bad(axum::http::StatusCode::BAD_REQUEST, e),
            }
        }
        other => bad(
            axum::http::StatusCode::BAD_REQUEST,
            format!("unknown mesh action '{other}': expected 'up', 'join_token' or 'peers'"),
        ),
    }
}

/// Await a mesh node start on the dedicated neuromesh runtime so the daemon's
/// request task never blocks its own executor.
async fn spawn_on_mesh_runtime_await<F, T>(fut: F) -> Result<T, String>
where
    F: std::future::Future<Output = Result<T, String>> + Send + 'static,
    T: Send + 'static,
{
    let (tx, rx) = tokio::sync::oneshot::channel();
    crate::synaptic_mesh::spawn_on_mesh_runtime(async move {
        let _ = tx.send(fut.await);
    });
    rx.await
        .map_err(|e| format!("mesh runtime task failed: {e}"))?
}

async fn handle_http_scenario(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Json(req): Json<serde_json::Value>,
) -> impl axum::response::IntoResponse {
    let principal = request_authenticated_principal(&headers);
    let body = crate::server::handle_scenario_with_auth(
        &req,
        &principal,
        state.embedder.clone(),
        state.vector_store.clone(),
    )
    .await;
    (
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        body,
    )
}

async fn handle_http_object_view(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Json(req): Json<serde_json::Value>,
) -> impl axum::response::IntoResponse {
    let principal = request_authenticated_principal(&headers);
    let body =
        crate::server::handle_object_view_with_auth(&req, &principal, state.vector_store.clone())
            .await;
    (
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        body,
    )
}

async fn handle_http_locate(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Json(req): Json<serde_json::Value>,
) -> impl axum::response::IntoResponse {
    let principal = request_authenticated_principal(&headers);
    let body = crate::server::handle_locate_with_auth(
        &req,
        Some(&principal),
        Some(&state.embedder),
        state.vector_store.clone(),
    )
    .await;
    (
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        body,
    )
}

async fn handle_http_diff_tour(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Json(mut req): Json<serde_json::Value>,
) -> impl axum::response::IntoResponse {
    if let Some(raw_root) = req
        .get("project_root")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
    {
        match caller_path_refusal(&state, raw_root) {
            Ok(canonical) => {
                req["project_root"] = serde_json::json!(canonical.to_string_lossy().into_owned());
            }
            Err((status, msg)) => {
                return (
                    status,
                    [(axum::http::header::CONTENT_TYPE, "application/json")],
                    serde_json::json!({ "ok": false, "error": msg }).to_string(),
                );
            }
        }
    }
    let principal = request_authenticated_principal(&headers);
    let body = crate::server::handle_diff_tour_with_auth(
        &req,
        Some(&principal),
        state.vector_store.clone(),
    )
    .await;
    (
        axum::http::StatusCode::OK,
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        body,
    )
}

async fn handle_http_insights(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Json(req): Json<serde_json::Value>,
) -> impl axum::response::IntoResponse {
    let principal = request_authenticated_principal(&headers);
    let body = crate::server::handle_insights_with_auth(
        &req,
        Some(&principal),
        state.vector_store.clone(),
    )
    .await;
    (
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        body,
    )
}

async fn handle_http_taxonomy(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Json(req): Json<serde_json::Value>,
) -> impl axum::response::IntoResponse {
    let principal = request_authenticated_principal(&headers);
    let body = crate::handlers::taxonomy::handle_taxonomy_with_auth_and_bus(
        &req,
        &principal,
        state.embedder.clone(),
        state.vector_store.clone(),
        Some(state.bus.clone()),
    )
    .await;
    (
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        body,
    )
}

async fn handle_http_ontology_catalog(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Json(req): Json<serde_json::Value>,
) -> impl axum::response::IntoResponse {
    let principal = request_authenticated_principal(&headers);
    let body = crate::handlers::ontology_catalog::handle_ontology_catalog_with_principal(
        &req,
        &principal,
        state.vector_store.clone(),
    )
    .await;
    (
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        body,
    )
}

async fn handle_http_learning_status() -> (
    axum::http::StatusCode,
    axum::Json<crate::learning::status::LearnStatus>,
) {
    let status =
        crate::learning::control::load_status(&crate::learning::control::default_learning_dir());
    (axum::http::StatusCode::OK, axum::Json(status))
}

async fn handle_http_learning_control(
    axum::Json(req): axum::Json<crate::learning::control::LearningControlRequest>,
) -> (axum::http::StatusCode, axum::Json<serde_json::Value>) {
    match crate::learning::control::apply_control(&req) {
        Ok(res) => match serde_json::to_value(res) {
            Ok(value) => (axum::http::StatusCode::OK, axum::Json(value)),
            Err(e) => (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                axum::Json(serde_json::json!({"ok": false, "error": e.to_string()})),
            ),
        },
        Err(e) => (
            axum::http::StatusCode::BAD_REQUEST,
            axum::Json(serde_json::json!({"ok": false, "error": e})),
        ),
    }
}

#[cfg(test)]
// These legacy tests hold process-wide env/credential locks across awaits by
// design (they serialize filesystem/token fixtures), and their fixture types
// predate the newer clippy lints. Scope the allows to tests only.
#[allow(
    clippy::await_holding_lock,
    clippy::type_complexity,
    clippy::cloned_ref_to_slice_refs
)]
mod tests {
    #[test]
    fn handle_http_sparql_forwards_authorization_header_value() {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            axum::http::header::AUTHORIZATION,
            "Bearer federated-token".parse().unwrap(),
        );
        let forwarded = headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok());
        assert_eq!(forwarded, Some("Bearer federated-token"));
    }

    #[test]
    fn failed_mesh_rebind_does_not_advance_bus_binding_or_bound() {
        struct FailingMeshSubscriber;
        #[async_trait::async_trait]
        impl crate::events::MemorySubscriber for FailingMeshSubscriber {
            fn name(&self) -> &'static str {
                "mesh_outbox"
            }

            async fn handle(
                &self,
                _event: &crate::events::ThalamicPulse,
                _token: &crate::events::RecursionToken,
                _ctx: &crate::events::SubscriberContext<'_>,
            ) -> Result<(), crate::events::SubscriberError> {
                Ok(())
            }

            fn refresh_mesh_binding(
                &self,
                _binding: crate::events::MeshCapture,
                _outbox_dir: &std::path::Path,
            ) -> Result<(), String> {
                Err("simulated rebind failure".to_string())
            }
        }

        let bus = crate::events::ThalamicBus::new(8);
        bus.register(Box::new(FailingMeshSubscriber));

        let previous = crate::events::MeshCapture {
            mesh_id: uuid::Uuid::new_v4(),
            epoch: 1,
        };
        bus.set_mesh_binding(previous);
        let mut bound = Some((previous.mesh_id, previous.epoch));

        let new_mesh_id = uuid::Uuid::new_v4();
        let outbox_dir = std::path::PathBuf::from("/tmp/does-not-matter");
        super::try_rebind_mesh(&bus, &mut bound, new_mesh_id, 2, &outbox_dir);

        assert_eq!(bound, Some((previous.mesh_id, previous.epoch)));
        assert_eq!(bus.mesh_binding(), Some(previous));
    }

    /// #748: recovery loop must stay armed after a clean pass so a completion
    /// whose emit fails later is replayed without a daemon restart.
    #[tokio::test(flavor = "multi_thread")]
    async fn startup_recovery_loop_stays_armed_after_clean_pass() {
        let tmp = tempfile::tempdir().unwrap();
        let store: std::sync::Arc<dyn crate::traits::VectorStore> = std::sync::Arc::new(
            crate::store::LadybugStore::for_testing(tmp.path().join("db"), 4).expect("store"),
        );
        store.init("MyProj").await.unwrap();

        let task_id = "task-rearm";
        let lesson_id = "lesson-rearm";
        let now = chrono::Utc::now().timestamp();
        let task_payload = crate::traits::MemoryPayload {
            content: "done task".to_string(),
            user_id: "u".to_string(),
            memory_type: "task".to_string(),
            agent_name: None,
            location: String::new(),
            location_lines: String::new(),
            metadata: serde_json::json!({
                "task": { "status": "done", "updated_at": now, "history": [] },
                "namespace": "MyProj"
            }),
        };
        store
            .upsert("MyProj", task_id, vec![0.0; 4], task_payload)
            .await
            .unwrap();
        let lesson_payload = crate::traits::MemoryPayload {
            content: "lesson".to_string(),
            user_id: "u".to_string(),
            memory_type: "fact".to_string(),
            agent_name: None,
            location: String::new(),
            location_lines: String::new(),
            metadata: serde_json::json!({ "extracted_from": [task_id] }),
        };
        store
            .upsert("MyProj", lesson_id, vec![0.0; 4], lesson_payload)
            .await
            .unwrap();
        let outbox_id = crate::task::completion_event_outbox_id(task_id);
        let outbox_payload = crate::traits::MemoryPayload {
            content: lesson_id.to_string(),
            user_id: "system".to_string(),
            memory_type: "event_outbox".to_string(),
            agent_name: None,
            location: String::new(),
            location_lines: String::new(),
            metadata: serde_json::json!({
                "event_outbox": {
                    "task_id": task_id,
                    "lesson_id": lesson_id,
                    "namespace": "MyProj",
                    "staged_at": now
                },
                "eligibility": "private"
            }),
        };

        // Clean pass first (no outbox row yet), then row appears after loop is
        // already armed; the loop must replay it without restart.
        let bus = std::sync::Arc::new(crate::events::ThalamicBus::new(32));
        let handle = tokio::spawn(super::run_startup_recovery_loop(
            store.clone(),
            bus.clone(),
            std::time::Duration::from_millis(20),
        ));

        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        assert!(
            store.get("MyProj", &outbox_id).await.unwrap().is_none(),
            "no row before insertion"
        );

        store
            .upsert("MyProj", &outbox_id, vec![0.0; 4], outbox_payload)
            .await
            .unwrap();

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            if store.get("MyProj", &outbox_id).await.unwrap().is_none() {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "re-armed loop must replay outbox row added after a clean pass (ns-748)"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        handle.abort();
    }

    #[test]
    fn mcp_envelope_validation_accepts_a_well_formed_request() {
        let request = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/list",
            "params": { "limit": 10 }
        });
        assert!(super::valid_mcp_envelope(&request));
        // An explicit null id is a JSON-RPC request, not a notification.
        let with_null_id = serde_json::json!({
            "jsonrpc": "2.0", "id": null, "method": "tools/list"
        });
        assert!(super::valid_mcp_envelope(&with_null_id));
    }

    #[test]
    fn mcp_envelope_validation_accepts_json_rpc_extension_members() {
        // JSON-RPC 2.0 allows additional request-object members; serde ignores
        // them, so a valid request carrying one must not be refused.
        let with_extension = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": { "name": "x" },
            "_meta": { "trace": "abc" },
            "clientInfo": { "name": "probe", "version": "1" }
        });
        assert!(super::valid_mcp_envelope(&with_extension));
        // Extensions are ignored before deserialization too: the typed request
        // has no deny_unknown_fields, so extra members must not break it.
        serde_json::from_value::<crate::server::JsonRpcRequest>(with_extension)
            .expect("extension members are ignored by the typed request");
    }

    #[test]
    fn mcp_envelope_validation_rejects_hostile_shapes_before_deserialization() {
        let bad = [
            serde_json::json!([]),
            serde_json::json!("tools/list"),
            serde_json::json!({"jsonrpc": "1.0", "method": "tools/list"}),
            serde_json::json!({"jsonrpc": "2.0"}),
            serde_json::json!({"jsonrpc": "2.0", "method": ""}),
            serde_json::json!({"jsonrpc": "2.0", "method": "tools/list", "params": "bad"}),
            serde_json::json!({"jsonrpc": "2.0", "method": "tools/list", "id": {"nested": 1}}),
            serde_json::json!({
                "jsonrpc": "2.0",
                "method": "tools/list",
                "params": { "blob": "x".repeat(super::MAX_MCP_ENVELOPE_BYTES + 1) }
            }),
        ];
        for value in bad {
            assert!(!super::valid_mcp_envelope(&value), "accepted {value}");
        }
    }

    #[test]
    fn mcp_envelope_admission_bounds_size_and_depth_before_typed_parse() {
        // Oversized envelope: over the byte budget the admission refuses before
        // any typed deserialization runs.
        let oversized = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": { "blob": "x".repeat(super::MAX_MCP_ENVELOPE_BYTES) }
        });
        assert!(super::validated_mcp_request(&oversized).is_none());
        // Deeply nested envelope: over the depth bound the admission refuses
        // before the typed parse walks it.
        let mut deep = serde_json::json!("x");
        for _ in 0..(super::MAX_MCP_JSON_NESTING_DEPTH + 4) {
            deep = serde_json::json!({ "nested": deep });
        }
        let deep_envelope = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": deep
        });
        assert!(super::validated_mcp_request(&deep_envelope).is_none());
        // A well-formed envelope still parses to the typed request.
        let good = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/list",
            "params": { "limit": 10 }
        });
        assert!(super::validated_mcp_request(&good).is_some());
    }

    /// §2.5: the transport header may delegate only for an admin base inside
    /// the authenticated admin-transport scope installed by `auth_middleware`.
    /// A bare `"admin"` principal string and every non-admin base are refused.
    #[test]
    fn request_authenticated_principal_header_rules() {
        use axum::http::{HeaderMap, HeaderValue};
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());

        // Restores on drop, so a panicking assertion cannot leak a privileged
        // principal into every later test in this process.
        let mut principal = crate::rebac::tests::EnvGuard::set("NEUROSTRATA_PRINCIPAL", "admin");
        let _strict = crate::rebac::tests::EnvGuard::unset("NEUROSTRATA_STRICT_REBAC");

        fn headers(value: Option<&'static str>) -> HeaderMap {
            let mut headers = HeaderMap::new();
            if let Some(value) = value {
                headers.insert("x-neurostrata-principal", HeaderValue::from_static(value));
            }
            headers
        }

        // Without the authenticated transport capability, the header is inert
        // even though the base principal string is "admin".
        assert_eq!(
            super::request_authenticated_principal(&headers(Some("eve"))),
            "admin",
            "a bare admin principal string cannot delegate without transport auth"
        );
        assert_eq!(
            super::as_authenticated_admin_transport(|| {
                super::request_authenticated_principal(&headers(Some("eve")))
            }),
            "eve",
            "admin may delegate inside the authenticated admin transport"
        );
        assert_eq!(
            super::as_authenticated_admin_transport(|| {
                super::request_authenticated_principal(&headers(Some("")))
            }),
            "admin",
            "an empty header changes nothing"
        );
        assert_eq!(
            super::as_authenticated_admin_transport(|| {
                super::request_authenticated_principal(&headers(None))
            }),
            "admin"
        );

        principal.update("alice");
        for scope in [false, true] {
            let resolve = || {
                let headers = headers(Some("admin"));
                if scope {
                    super::as_authenticated_admin_transport(|| {
                        super::request_authenticated_principal(&headers)
                    })
                } else {
                    super::request_authenticated_principal(&headers)
                }
            };
            assert_eq!(
                resolve(),
                "alice",
                "a non-admin base can never become admin via the header"
            );
        }
        assert_eq!(
            super::request_authenticated_principal(&headers(Some("alice"))),
            "alice"
        );
        assert_eq!(
            super::request_authenticated_principal(&headers(None)),
            "alice"
        );

        // The session principal is a transport claim like any other: only an
        // admin-authenticated base may delegate it, and a non-admin base that
        // sends a session id stays itself. The event body's session_id never
        // participates in this decision.
        principal.update("anonymous");
        assert_eq!(
            super::request_authenticated_principal(&headers(Some("ses-victim"))),
            "anonymous",
            "a non-admin base cannot name a session principal via the header"
        );
        // A second non-admin base: delegation is admin-only, not
        // "everything except anonymous".
        principal.update("owner");
        assert_eq!(
            super::request_authenticated_principal(&headers(Some("ses-victim"))),
            "owner",
            "a non-admin owner base cannot name a session principal via the header"
        );
        principal.update("admin");
        assert_eq!(
            super::as_authenticated_admin_transport(|| {
                super::request_authenticated_principal(&headers(Some("ses-victim")))
            }),
            "ses-victim",
            "admin transport delegation may name a session principal"
        );
    }

    /// `/cli/root` takes a caller path, so it is held to the same policy as
    /// `/ingest`: a root outside the startup root and the allowlist is
    /// refused before the registry is touched.
    #[tokio::test]
    async fn cli_root_refuses_a_root_outside_the_caller_path_policy() {
        let tmp = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(tmp.path()).unwrap();
        let served = base.join("served");
        let outside = base.join("outside");
        for dir in [&served, &outside] {
            std::fs::create_dir_all(dir).unwrap();
            crate::root_marker::write_new_marker(
                dir,
                &crate::root_marker::RootConfig::new("example-project"),
            )
            .unwrap();
        }
        let state = caller_path_state(&served, vec![]).await;
        let req = |root: &Path| RootReq {
            op: "cache_root".to_string(),
            namespace: "example-project".to_string(),
            root: root.to_string_lossy().into_owned(),
        };
        let err = handle_cli_root(State(state.clone()), Json(req(&outside)))
            .await
            .unwrap_err();
        assert_eq!(err.0, axum::http::StatusCode::FORBIDDEN, "{}", err.1);
        assert!(err.1.contains("allowed_external_dirs"), "{}", err.1);
        let inside = handle_cli_root(State(state.clone()), Json(req(&served))).await;
        assert!(
            !matches!(&inside, Err((code, _)) if *code == axum::http::StatusCode::FORBIDDEN),
            "{inside:?}"
        );
        // The allowlist admits it.
        let allowed = caller_path_state(&served, vec![outside.clone()]).await;
        let listed = handle_cli_root(State(allowed), Json(req(&outside))).await;
        assert!(
            !matches!(&listed, Err((code, _)) if *code == axum::http::StatusCode::FORBIDDEN),
            "{listed:?}"
        );
    }

    #[tokio::test]
    async fn cli_root_cache_root_op_sets_only_the_cache() {
        use crate::guard::testkit::{MockStore, StubEmbedder};
        let store: std::sync::Arc<dyn crate::traits::VectorStore> =
            std::sync::Arc::new(MockStore::new());
        let emb: std::sync::Arc<dyn crate::traits::Embedder> = std::sync::Arc::new(StubEmbedder);
        let tmp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(tmp.path())
            .unwrap()
            .join("example-project");
        std::fs::create_dir_all(&root).unwrap();
        let req = |op: &str, root: &str| super::RootReq {
            op: op.to_string(),
            namespace: "example-project".to_string(),
            root: root.to_string(),
        };

        // No marker, or one for another namespace: the caller path is refused.
        let err = super::cli_root_value(&store, &emb, &req("cache_root", &root.to_string_lossy()))
            .await
            .unwrap_err();
        assert_eq!(err.0, axum::http::StatusCode::BAD_REQUEST, "{}", err.1);
        let other = crate::root_marker::RootConfig::new("other-project");
        crate::root_marker::write_new_marker(&root, &other).unwrap();
        let err = super::cli_root_value(&store, &emb, &req("cache_root", &root.to_string_lossy()))
            .await
            .unwrap_err();
        assert_eq!(err.0, axum::http::StatusCode::BAD_REQUEST, "{}", err.1);
        assert_eq!(
            crate::registry::cached_project_root(&store, "example-project")
                .await
                .unwrap(),
            None
        );

        let cfg = crate::root_marker::RootConfig::new("example-project");
        crate::root_marker::replace_marker(&root, &cfg).unwrap();
        let v = super::cli_root_value(&store, &emb, &req("cache_root", &root.to_string_lossy()))
            .await
            .unwrap();
        assert_eq!(v["ok"], serde_json::json!(true), "{v}");
        assert_eq!(v["namespace"], serde_json::json!("example-project"));
        assert_eq!(
            crate::registry::cached_project_root(&store, "example-project")
                .await
                .unwrap(),
            Some(root.to_string_lossy().into_owned())
        );
        // The daemon writes no file in the folder: only the test's marker.
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1);
        assert_eq!(
            std::fs::read_dir(root.join(".NeuroStrata"))
                .unwrap()
                .count(),
            1
        );

        // The removed writer ops and a relative root are refused.
        for op in ["setup", "set"] {
            let err = super::cli_root_value(&store, &emb, &req(op, &root.to_string_lossy()))
                .await
                .unwrap_err();
            assert_eq!(err.0, axum::http::StatusCode::BAD_REQUEST, "{op}");
        }
        let err = super::cli_root_value(&store, &emb, &req("cache_root", "relative/dir"))
            .await
            .unwrap_err();
        assert_eq!(err.0, axum::http::StatusCode::BAD_REQUEST);
    }

    #[test]
    fn gate_scope_is_optional_for_older_cli_callers() {
        let old: TaskGateReq = serde_json::from_value(serde_json::json!({
            "namespace": "NeuroStrata",
            "strict": true,
        }))
        .unwrap();
        assert_eq!(old.scope, None);

        let scoped: TaskGateReq = serde_json::from_value(serde_json::json!({
            "namespace": "NeuroStrata",
            "strict": true,
            "scope": { "branch": "main", "worktree": "/repo/main" },
        }))
        .unwrap();
        assert_eq!(scoped.scope.unwrap().branch.as_deref(), Some("main"));
    }

    use super::*;
    use crate::events::{RecursionToken, ThalamicPulse};
    use crate::traits::{MemoryPayload, RelocateOutcome, SearchResult};
    use async_trait::async_trait;
    use std::time::{Duration, Instant};

    #[test]
    fn daemon_token_tests_never_touch_real_home_config() {
        let path = token_path();
        if let Ok(dir) = std::env::var("NEUROSTRATA_TOKEN_DIR") {
            assert!(
                path.starts_with(dir),
                "the token path must honor NEUROSTRATA_TOKEN_DIR, got {}",
                path.display()
            );
        } else {
            let temp = std::env::temp_dir();
            assert!(
                path.starts_with(&temp),
                "under test the token path must live in a process-isolated temp dir, got {}",
                path.display()
            );
            assert!(
                path.to_string_lossy()
                    .contains(&format!("neurostrata-test-token-{}", std::process::id())),
                "the temp dir is scoped to this process: {}",
                path.display()
            );
        }
        let real = crate::util::home_dir()
            .unwrap_or_default()
            .join(".config")
            .join("neurostrata")
            .join("daemon.token");
        assert_ne!(
            path, real,
            "token tests must never resolve to the operator's real daemon.token"
        );
    }

    #[test]
    fn the_first_retry_comes_quickly() {
        // The quiet moment a checkpoint needs can open as soon as one query
        // finishes, so the first wait is seconds, not the full interval.
        assert!(checkpoint_backoff(1) < std::time::Duration::from_secs(5));
    }

    #[test]
    fn repeated_failures_back_off_but_never_give_up_for_long() {
        let waits: Vec<u64> = (1..=8).map(|n| checkpoint_backoff(n).as_secs()).collect();

        assert!(
            waits.windows(2).all(|w| w[1] >= w[0]),
            "{:?} should not shrink",
            waits
        );
        assert!(
            waits.iter().all(|w| *w <= 30),
            "a lull must never be missed by more than half a minute: {:?}",
            waits
        );
        assert_eq!(*waits.last().unwrap(), 30, "and it settles at the cap");
    }

    #[test]
    fn a_closing_console_gets_less_time_than_windows_allows() {
        assert!(
            final_checkpoint_budget(ShutdownCause::ConsoleClosing)
                < std::time::Duration::from_secs(5)
        );
    }

    #[test]
    fn an_explicit_stop_waits_out_a_busy_engine() {
        assert!(
            final_checkpoint_budget(ShutdownCause::Requested) >= std::time::Duration::from_secs(30)
        );
    }

    #[test]
    fn only_a_closing_console_stops_without_waiting_for_an_ingest() {
        assert_eq!(
            ingest_wait_budget(ShutdownCause::ConsoleClosing),
            std::time::Duration::ZERO
        );
        assert!(ingest_wait_budget(ShutdownCause::Requested) >= std::time::Duration::from_secs(60));
    }

    #[test]
    fn the_exe_fingerprint_is_stable_and_covers_the_file() {
        let (h1, l1) = super::exe_fingerprint();
        let (h2, l2) = super::exe_fingerprint();
        assert_eq!((h1, l1), (h2, l2));
        assert!(l1 > 0);
    }

    /// An embedder with no model behind it: the daemon's startup path never
    /// embeds, and `dimensions()` is the value threaded into the bus's
    /// subscribers, so the stub's width is what their writes must carry.
    struct StubEmbedder {
        dimensions: usize,
    }

    #[async_trait]
    impl crate::traits::Embedder for StubEmbedder {
        async fn embed(&self, _text: &str) -> anyhow::Result<Vec<f32>> {
            Ok(vec![0.0; self.dimensions])
        }
        fn dimensions(&self) -> usize {
            self.dimensions
        }
    }

    /// A store that remembers every upsert -- `(namespace, id, vector width,
    /// memory_type)` -- and answers everything else with a trivial result.
    /// The bus rows are the point of the assertion; nothing in these tests
    /// reads them back through a query path. `seeded` rows are what `get`
    /// serves, so a test can start with a row already in the store.
    #[derive(Default)]
    struct RecordingStore {
        upserts: Mutex<Vec<(String, String, usize, String)>>,
        seeded: Mutex<Vec<(String, String, Vec<f32>, MemoryPayload)>>,
    }

    impl RecordingStore {
        fn upserts(&self) -> Vec<(String, String, usize, String)> {
            self.upserts
                .lock()
                .expect("recording store poisoned")
                .clone()
        }

        fn holding(namespace: &str, id: &str, memory_type: &str) -> Self {
            let store = RecordingStore::default();
            store
                .seeded
                .lock()
                .expect("recording store poisoned")
                .push((
                    namespace.to_string(),
                    id.to_string(),
                    vec![0.0; 8],
                    MemoryPayload {
                        content: "a row worth tombstoning".to_string(),
                        memory_type: memory_type.to_string(),
                        location: String::new(),
                        user_id: "test".to_string(),
                        agent_name: None,
                        location_lines: String::new(),
                        metadata: serde_json::json!({ "origin": "seed" }),
                    },
                ));
            store
        }
    }

    #[async_trait]
    impl crate::traits::VectorStore for RecordingStore {
        async fn init(&self, _namespace: &str) -> anyhow::Result<()> {
            Ok(())
        }
        async fn active_generation_snapshot(
            &self,
            _namespace: &str,
        ) -> anyhow::Result<Vec<(String, u64, u64)>> {
            // This double models no ingestion generations at all, so the
            // applicable answer is an explicit empty snapshot ("checked,
            // none") -- not a synthesized version-0 row.
            Ok(Vec::new())
        }
        async fn upsert(
            &self,
            namespace: &str,
            id: &str,
            vector: Vec<f32>,
            payload: MemoryPayload,
        ) -> anyhow::Result<crate::traits::UpsertReport> {
            self.upserts
                .lock()
                .expect("recording store poisoned")
                .push((
                    namespace.to_string(),
                    id.to_string(),
                    vector.len(),
                    payload.memory_type,
                ));
            Ok(crate::traits::UpsertReport {
                id: id.to_string(),
                deferred_edges: Vec::new(),
            })
        }
        async fn search(
            &self,
            _namespace: &str,
            _vector: Vec<f32>,
            _limit: usize,
            _include_tasks: bool,
            _include_archived: bool,
        ) -> anyhow::Result<Vec<SearchResult>> {
            Ok(Vec::new())
        }
        async fn delete(&self, _namespace: &str, _id: &str) -> anyhow::Result<()> {
            Ok(())
        }
        async fn clear_ingested(&self, _namespace: &str) -> anyhow::Result<()> {
            Ok(())
        }
        async fn relink_edges(&self, _namespace: &str, _source_key: &str) -> anyhow::Result<usize> {
            Ok(0)
        }
        async fn list(
            &self,
            _namespace: &str,
            _user_id: Option<&str>,
            _memory_type: Option<&str>,
        ) -> anyhow::Result<Vec<SearchResult>> {
            Ok(Vec::new())
        }
        async fn get(
            &self,
            namespace: &str,
            id: &str,
        ) -> anyhow::Result<Option<(Vec<f32>, MemoryPayload)>> {
            Ok(self
                .seeded
                .lock()
                .expect("recording store poisoned")
                .iter()
                .find(|(ns, seeded_id, _, _)| ns == namespace && seeded_id == id)
                .map(|(_, _, vector, payload)| (vector.clone(), payload.clone())))
        }
        async fn relocate(
            &self,
            _id: &str,
            _from: &str,
            _to: &str,
        ) -> anyhow::Result<RelocateOutcome> {
            Ok(RelocateOutcome::Moved)
        }
        async fn list_namespaces(&self) -> anyhow::Result<Vec<String>> {
            Ok(Vec::new())
        }
        async fn list_marked_registry_rows(
            &self,
            _namespace: &str,
            _limit: usize,
        ) -> anyhow::Result<Vec<crate::traits::SearchResult>> {
            // No registry rows are ever seeded here: the honest answer is an
            // empty list, not the trait's "unsupported" error.
            Ok(Vec::new())
        }
        async fn export_graph(
            &self,
            _include_retired: bool,
            _include_archived: bool,
            _project_contexts: &std::collections::HashMap<String, PathBuf>,
            _anchor_override: Option<&crate::source_context::ScopedAnchorOverride>,
        ) -> anyhow::Result<serde_json::Value> {
            Ok(serde_json::json!({"nodes": [], "links": []}))
        }
        async fn increment_access_count(&self, _namespace: &str, _id: &str) -> anyhow::Result<()> {
            Ok(())
        }
        async fn export_database(&self, _dir: &str) -> anyhow::Result<()> {
            Ok(())
        }
        async fn checkpoint(&self) -> anyhow::Result<()> {
            Ok(())
        }
        fn is_dirty(&self) -> bool {
            false
        }

        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    impl crate::traits::AsAny for RecordingStore {
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    /// A throwaway project root, named like the subscriber tests' scratch
    /// directories so an earlier run's leftover can never be read as this
    /// run's output.
    fn scratch_root(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "neurostrata-daemon-bus-test-{}-{}",
            std::process::id(),
            tag
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    /// What the daemon registers and what its store then sees, one level below
    /// the router: the pulse goes through the real dispatcher into the real
    /// v1 subscribers. `Created` must flip the freshness sentinel through the
    /// attached store, and `GuardedActionFired` must write exactly one audit
    /// row -- both at the embedder's width. If `attach_store` had never run,
    /// the subscribers would dispatch against the bus's inert stand-in and
    /// this store would record nothing at all.
    #[tokio::test]
    async fn daemon_builds_a_bus_of_four_subscribers_wired_to_its_store() {
        const DIMENSIONS: usize = 42;
        let store = Arc::new(RecordingStore::default());
        let bus = build_thalamic_bus(store.clone(), DIMENSIONS, scratch_root("wiring"));

        // Step 1's subject: exactly the four production subscribers are
        // registered (the v1 trio plus post_ingest_normalize).
        let m = bus.metrics();
        assert_eq!(
            m.subscribers, 4,
            "the daemon bus must carry the four production subscribers: {m:?}"
        );

        bus.emit(
            ThalamicPulse::Created {
                id: "m1".into(),
                namespace: "bus-test".into(),
                kind: "fact".into(),
            },
            &RecursionToken::root(),
        );
        bus.emit(
            ThalamicPulse::GuardedActionFired {
                trace_id: "t1".into(),
                action_type: "shell".into(),
                payload_hash: 0x1234_5678,
                verdict: "allow".into(),
                rule_ids_triggered: vec![],
                namespace: "bus-test".into(),
            },
            &RecursionToken::root(),
        );

        // Poll the dispatcher's own count instead of guessing a sleep: every
        // subscriber has run only once `dispatcher_handled` reaches the two
        // pulses emitted.
        let deadline = Instant::now() + Duration::from_secs(5);
        while bus.metrics().dispatcher_handled < 2 {
            assert!(
                Instant::now() < deadline,
                "the dispatcher stalled: {:?}",
                bus.metrics()
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let rows = store.upserts();
        // Created flips the sentinel once; the guard pulse flips it again
        // (every pulse is a mutation of what the store holds, including the
        // audit row itself) and logs its own row. The order is the
        // registration order.
        let kinds: Vec<&str> = rows.iter().map(|r| r.3.as_str()).collect();
        assert_eq!(
            kinds,
            vec!["freshness_flag", "freshness_flag", "guard_event"],
            "the daemon bus's subscribers write exactly the sentinel and audit rows: {rows:?}"
        );
        for (namespace, _id, width, _kind) in &rows {
            assert_eq!(namespace, "bus-test", "rows land in the pulse's namespace");
            assert_eq!(
                *width, DIMENSIONS,
                "subscribers constructed from the embedder's width, or the engine rejects the row"
            );
        }
    }

    /// The judge's durable-wiring proof: the daemon bus that
    /// `build_thalamic_bus` returns really attaches the event outbox, a pulse
    /// is durably appended *and* acknowledged, and an entry that survived a
    /// crash before acknowledgment is replayed into the subscribers by the
    /// next build over the same directory.
    #[tokio::test]
    async fn the_daemon_bus_attaches_a_durable_outbox_and_replays_it() {
        use crate::events::{EventClass, EventOutbox};

        const DIMENSIONS: usize = 8;
        let outbox_dir = scratch_root("durable-outbox");
        let audit = |trace_id: &str| ThalamicPulse::GuardedActionFired {
            trace_id: trace_id.to_string(),
            action_type: "shell".into(),
            payload_hash: 7,
            verdict: "allow".into(),
            rule_ids_triggered: vec![],
            namespace: "durable".into(),
        };

        let store = Arc::new(RecordingStore::default());
        let bus = build_thalamic_bus_at(
            store.clone(),
            DIMENSIONS,
            scratch_root("durable-proj-a"),
            outbox_dir.clone(),
        );
        assert!(
            bus.metrics().outbox_attached,
            "build_thalamic_bus must attach the durable event outbox"
        );

        // Live path: append + delivery + acknowledgment.
        bus.emit_checked(audit("a1"), &RecursionToken::root())
            .await
            .expect("the audit append succeeds");
        let outbox = bus.outbox().expect("outbox attached");
        let deadline = Instant::now() + Duration::from_secs(5);
        while outbox.offset(EventClass::Audit) < 1 {
            assert!(
                Instant::now() < deadline,
                "the audit delivery never acknowledged: {:?}",
                bus.metrics()
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            store.upserts().iter().any(|row| row.3 == "guard_event"),
            "the live audit pulse produced its row"
        );

        // Crash between the durable append and the acknowledgment: the entry
        // exists on disk and the next daemon build must replay it.
        let crashed = EventOutbox::open(&outbox_dir).expect("reopen the outbox");
        let seq = crashed
            .append(EventClass::Audit, &audit("a2"))
            .expect("append an unacknowledged entry");
        assert_eq!(seq, 2);
        drop(crashed);

        let restarted_store = Arc::new(RecordingStore::default());
        let restarted = build_thalamic_bus_at(
            restarted_store.clone(),
            DIMENSIONS,
            scratch_root("durable-proj-b"),
            outbox_dir.clone(),
        );
        let replayed = restarted.outbox().expect("outbox attached");
        let deadline = Instant::now() + Duration::from_secs(5);
        while replayed.offset(EventClass::Audit) < 2 {
            assert!(
                Instant::now() < deadline,
                "the unacknowledged entry was never replayed: {:?}",
                restarted.metrics()
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            restarted_store
                .upserts()
                .iter()
                .any(|row| row.3 == "guard_event"),
            "the replayed audit entry reached the daemon's subscribers"
        );
        assert!(
            replayed.pending(EventClass::Audit).is_empty(),
            "the replayed entry is acknowledged, not left queued"
        );
    }

    /// C2: the anchor must come from configuration, not the process's
    /// directory -- `systemd --user` starts the daemon in `$HOME`, and a
    /// pointer echo written there belongs to no project. Both resolution
    /// branches are contract: env wins, and only an unset env falls back.
    #[test]
    fn project_root_comes_from_the_env_and_falls_back_to_the_cwd() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let configured = scratch_root("root-env");
        let mut root_env = crate::rebac::tests::EnvGuard::set(
            PROJECT_ROOT_ENV,
            configured.to_str().expect("utf-8 scratch root"),
        );
        assert_eq!(
            resolve_project_root(),
            configured,
            "the env var names the served project even though the process sits elsewhere"
        );

        root_env.clear();
        assert_eq!(
            resolve_project_root(),
            std::env::current_dir().unwrap(),
            "with no env var the daemon serves the tree it was started from"
        );
        assert!(
            std::env::var_os(PROJECT_ROOT_ENV).is_none(),
            "the var is restored to unset so no later test observes this root"
        );
    }

    /// The single reader's contract: unset and empty both fall back; any
    /// non-empty value (even whitespace) is a root.
    #[test]
    fn the_project_root_env_reader_treats_unset_and_empty_alike() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut root_env = crate::rebac::tests::EnvGuard::set(PROJECT_ROOT_ENV, "");
        assert_eq!(project_root_env(), None, "an empty var falls back");
        root_env.update("  ");
        assert_eq!(
            project_root_env(),
            Some(PathBuf::from("  ")),
            "whitespace is a value, not empty"
        );
        root_env.update("/tmp/root-env-reader");
        assert_eq!(
            project_root_env(),
            Some(PathBuf::from("/tmp/root-env-reader"))
        );
        root_env.clear();
        assert_eq!(project_root_env(), None, "unset falls back");
    }

    /// The served root decides where the daemon writes files, so the cwd
    /// counts only when it is a project; the env var always wins.
    #[test]
    fn the_cwd_is_served_only_when_it_is_a_project() {
        let home = scratch_root("served-home");
        std::fs::create_dir_all(home.join(".NeuroStrata")).unwrap();
        std::fs::write(home.join(".NeuroStrata").join("config.json"), "{}").unwrap();
        assert_eq!(
            served_root_for(None, &home, Some(&home)),
            None,
            "the home folder is never served, even with a project config"
        );

        // A filesystem root is refused before the project probe runs, so no
        // config there could make it served (the same refusal as the home
        // folder; "/" is the only root a test can name portably).
        assert_eq!(
            served_root_for(None, Path::new("/"), None),
            None,
            "a filesystem root is never served"
        );

        let plain = scratch_root("served-plain");
        std::fs::create_dir_all(&plain).unwrap();
        assert_eq!(
            served_root_for(None, &plain, None),
            None,
            "no .git, no config"
        );

        let leftovers = scratch_root("served-leftovers");
        std::fs::create_dir_all(leftovers.join(".NeuroStrata").join("plugins")).unwrap();
        assert_eq!(
            served_root_for(None, &leftovers, None),
            None,
            "a bare .NeuroStrata folder left by an earlier daemon is no project"
        );

        let checkout = scratch_root("served-git");
        std::fs::create_dir_all(checkout.join(".git")).unwrap();
        assert_eq!(
            served_root_for(None, &checkout, None),
            Some(checkout.clone())
        );

        // A linked worktree's `.git` is a FILE naming its gitdir, not a
        // directory; it is still a checkout root and must be served. The
        // layout is git's real one: `<main>/.git/worktrees/<name>/` with a
        // `commondir` file pointing back at `<main>/.git`, so the common-dir
        // reader is exercised, not only `.git` existence.
        let linked = scratch_root("served-git-file");
        let main = scratch_root("served-git-file-main");
        let admin = main.join(".git").join("worktrees").join("served-git-file");
        std::fs::create_dir_all(&admin).unwrap();
        std::fs::create_dir_all(&linked).unwrap();
        std::fs::write(admin.join("commondir"), "../..\n").unwrap();
        std::fs::write(
            linked.join(".git"),
            format!("gitdir: {}\n", admin.display()),
        )
        .unwrap();
        let common = crate::paths::common_git_dir(&linked.to_string_lossy())
            .expect("a linked worktree has a common git dir");
        assert_eq!(
            std::fs::canonicalize(&common).unwrap(),
            std::fs::canonicalize(main.join(".git")).unwrap(),
            "a linked worktree resolves through commondir to the main git dir"
        );
        assert_eq!(
            served_root_for(None, &linked, None),
            Some(linked.clone()),
            "a .git file (linked worktree) is a checkout too"
        );

        let configured = scratch_root("served-config");
        std::fs::create_dir_all(configured.join(".NeuroStrata")).unwrap();
        std::fs::write(configured.join(".NeuroStrata").join("config.json"), "{}").unwrap();
        assert_eq!(
            served_root_for(None, &configured, None),
            Some(configured.clone())
        );

        let workspace = scratch_root("served-workspace");
        std::fs::create_dir_all(workspace.join("app").join(".git")).unwrap();
        assert_eq!(
            served_root_for(None, &workspace, None),
            None,
            "a workspace folder above checkouts is no project by itself"
        );
        std::fs::create_dir_all(workspace.join(".NeuroStrata")).unwrap();
        std::fs::write(workspace.join(".NeuroStrata").join("config.json"), "{}").unwrap();
        assert_eq!(
            served_root_for(None, &workspace, None),
            Some(workspace.clone()),
            "a project config counts even above a nested checkout"
        );

        let dotfiles_home = scratch_root("served-dotfiles-home");
        let bin = dotfiles_home.join(".cargo").join("bin");
        std::fs::create_dir_all(dotfiles_home.join(".git")).unwrap();
        std::fs::create_dir_all(&bin).unwrap();
        assert_eq!(
            served_root_for(None, &bin, Some(&dotfiles_home)),
            None,
            "a folder inside a home that is a dotfiles checkout is no project"
        );

        assert_eq!(
            served_root_for(Some(checkout.clone()), &plain, None),
            Some(checkout),
            "the env var names the served project wherever the daemon sits"
        );
    }

    /// The same assertion one level up: through `daemon_bus`, the only
    /// production construction path, the registered `EpisodicPointerEcho`
    /// writes under the configured root. Mutation-proof -- re-point the env
    /// var and the echo follows to the new root and abandons the old one.
    #[tokio::test]
    async fn the_daemon_anchors_its_pointer_echo_at_the_env_project_root() {
        const DIMENSIONS: usize = 8;
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        fn echoed(root: &std::path::Path) -> Option<String> {
            std::fs::read_to_string(
                root.join(".NeuroStrata")
                    .join("sessions")
                    .join("current.md"),
            )
            .ok()
        }
        async fn dispatched(bus: &Arc<ThalamicBus>, pulses: u64) {
            let deadline = Instant::now() + Duration::from_secs(5);
            while bus.metrics().dispatcher_handled < pulses {
                assert!(
                    Instant::now() < deadline,
                    "the dispatcher stalled: {:?}",
                    bus.metrics()
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }

        let store = Arc::new(RecordingStore::default());
        let root_a = scratch_root("anchor-a");
        let mut root_env = crate::rebac::tests::EnvGuard::set(
            PROJECT_ROOT_ENV,
            root_a.to_str().expect("utf-8 scratch root"),
        );

        let bus = daemon_bus(store.clone(), DIMENSIONS);
        bus.emit(
            ThalamicPulse::Created {
                id: "c2-a".into(),
                namespace: "bus-test".into(),
                kind: "fact".into(),
            },
            &RecursionToken::root(),
        );
        dispatched(&bus, 1).await;

        let text_a = echoed(&root_a).expect("the pointer lands under the configured root");
        assert!(
            text_a.contains("c2-a"),
            "the echo carries the pulse id: {text_a}"
        );
        if let Some(cwd_text) = echoed(&std::env::current_dir().unwrap()) {
            assert!(
                !cwd_text.contains("c2-a"),
                "the configured root served the echo, not the daemon's cwd"
            );
        }

        // Re-point the env var: a bus built afterwards follows, and the
        // root that stopped being configured sees nothing new.
        let root_b = scratch_root("anchor-b");
        root_env.update(root_b.to_str().expect("utf-8 scratch root"));

        let bus = daemon_bus(store.clone(), DIMENSIONS);
        bus.emit(
            ThalamicPulse::Created {
                id: "c2-b".into(),
                namespace: "bus-test".into(),
                kind: "fact".into(),
            },
            &RecursionToken::root(),
        );
        dispatched(&bus, 1).await;

        let text_b = echoed(&root_b).expect("re-pointing the env var re-anchors the echo");
        assert!(
            text_b.contains("c2-b"),
            "the echo carries the pulse id: {text_b}"
        );
        assert!(
            !echoed(&root_a).unwrap().contains("c2-b"),
            "the old root never sees pulses emitted after it stopped being configured"
        );
        root_env.clear();
        assert!(
            std::env::var_os(PROJECT_ROOT_ENV).is_none(),
            "the var is restored to unset so no later test observes this root"
        );
    }

    /// The cheap proof the two env tests above are serialised, not merely
    /// well-behaved by luck: mutate `PROJECT_ROOT_ENV` twice under
    /// `ENV_LOCK`, and each pass must see exactly what it set -- a stale
    /// value from a concurrent test would trip the first assertion, and a
    /// leaked value would trip the last.
    #[test]
    fn the_env_lock_makes_repeated_mutation_deterministic() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        for tag in ["pass-one", "pass-two"] {
            let root = scratch_root(tag);
            let mut root_env = crate::rebac::tests::EnvGuard::set(
                PROJECT_ROOT_ENV,
                root.to_str().expect("utf-8 scratch root"),
            );
            assert_eq!(
                resolve_project_root(),
                root,
                "{tag}: the root resolved is the one this test just set, with no interference"
            );
            root_env.clear();
            assert!(
                std::env::var_os(PROJECT_ROOT_ENV).is_none(),
                "{tag}: the var is cleared at the end of every pass"
            );
        }
    }

    /// The init-order drill (Step 6): a request that lands immediately after
    /// the daemon starts serving must find the bus already registered -- the
    /// bus is built before the HTTP server binds, so the first
    /// `POST /bus/metrics` of the process reports all four subscribers. If
    /// startup served before finishing the bus, this is the request that
    /// would catch it, at the same endpoint Step 7 curls against the live
    /// daemon.
    #[tokio::test(flavor = "multi_thread")]
    async fn start_daemon_on_refuses_a_non_loopback_bind_before_binding() {
        let err = start_daemon_on(
            "0.0.0.0:34343".to_string(),
            Arc::new(StubEmbedder { dimensions: 8 }),
            Arc::new(RecordingStore::default()),
            None,
        )
        .await
        .expect_err("non-loopback bind must be refused");
        let said = err.to_string();
        assert!(
            said.contains("loopback-only")
                && said.contains("non-loopback")
                && said.contains("daemon bind address"),
            "the refusal must name the restriction and the origin: {said}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_bus_is_live_before_the_first_request() {
        // This test spawns outside the spawn_test_daemon funnel, so it
        // takes the credential-file lock itself, before the spawn and
        // until after its inline shutdown below completes -- the same
        // span the funnel covers (see CREDENTIAL_FILE_TEST_LOCK).
        let _credential_guard = credential_file_test_lock();
        // An ephemeral port, and the full production startup sequence: the
        // machine's live daemon owns 34343, and a test must never contend
        // with it.
        let probe = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = probe.local_addr().unwrap().to_string();
        drop(probe);

        let daemon = tokio::spawn(start_daemon_on(
            addr.clone(),
            Arc::new(StubEmbedder { dimensions: 8 }),
            Arc::new(RecordingStore::default()),
            None,
        ));
        let base = format!("http://{addr}");
        let client = reqwest::Client::new();

        // Wait for the listener to answer at all; a daemon that could not
        // bind fails its own join below rather than hanging here.
        wait_for_serving(&client, &addr).await;

        // The authenticated client is built only AFTER the daemon answers:
        // the daemon creates daemon.token during startup, and reading the
        // file before then races creation -- on a fresh HOME (CI) the file
        // does not exist yet, the client goes out tokenless, and every
        // authenticated route answers 401.
        let mut headers = reqwest::header::HeaderMap::new();
        let token_dir = token_config_dir();
        let daemon_path = token_dir.join("daemon.token");
        if let Ok(token) = std::fs::read_to_string(&daemon_path) {
            let trimmed = token.trim();
            if !trimmed.is_empty() {
                if let Ok(val) =
                    reqwest::header::HeaderValue::from_str(&format!("Bearer {}", trimmed))
                {
                    headers.insert(reqwest::header::AUTHORIZATION, val);
                }
            }
        }
        // The helper client is the operator's own client: it also carries
        // the operator token, so the destructive routes (its /shutdown
        // cleanup above all) keep working under the operator tier.
        let operator_path = token_dir.join("operator.token");
        if let Ok(operator) = std::fs::read_to_string(&operator_path) {
            let trimmed = operator.trim();
            if !trimmed.is_empty() {
                if let Ok(val) = reqwest::header::HeaderValue::from_str(trimmed) {
                    headers.insert("x-neurostrata-operator", val);
                }
            }
        }
        let client = reqwest::Client::builder()
            .default_headers(headers)
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());

        let response = client
            .post(format!("{base}/bus/metrics"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        let body = response.text().await.unwrap();
        assert!(
            body.contains("\"subscribers\":4"),
            "the first request after start must see the fully wired bus, got: {body}"
        );

        // Stop it over the same path the CLI uses, and require the shutdown
        // to finish cleanly rather than leaving the task running to test end.
        client
            .post(format!("{base}/shutdown"))
            .send()
            .await
            .unwrap();
        daemon.await.unwrap().unwrap();
    }

    /// Wait until the daemon on `addr` answers `GET /health`, or panic.
    /// The budget is ~20 s (2000 x 10 ms): debug startup on a slow machine
    /// takes longer than the old 5 s budget, dominated by `exe_fingerprint`
    /// hashing the ~700 MB debug test binary before bind. A genuinely
    /// wedged daemon fails here instead of hanging.
    async fn wait_for_serving(client: &reqwest::Client, addr: &str) {
        let base = format!("http://{addr}");
        let mut serving = false;
        for _ in 0..2000 {
            if client
                .get(format!("{base}/health"))
                .send()
                .await
                .map(|r| r.status().is_success())
                .unwrap_or(false)
            {
                serving = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(serving, "daemon never started serving on {addr}");
    }

    /// The daemon on an ephemeral port, and a client that has waited until it
    /// answers. An ephemeral port because the machine's live daemon owns
    /// 34343, and the full production startup sequence so the routes under test
    /// are the ones production registers.
    ///
    /// Also returns the credential-file test lock guard, acquired BEFORE
    /// the spawn: startup load-or-creates the real token files and this
    /// helper (and `stop_test_daemon`) reread them, while the server
    /// proxy tests replace the same files with fixtures. The caller
    /// binds the guard for its whole body, so it drops only after the
    /// daemon has been stopped -- see `CREDENTIAL_FILE_TEST_LOCK`.
    async fn spawn_test_daemon_with(
        store: Arc<RecordingStore>,
    ) -> (
        String,
        reqwest::Client,
        tokio::task::JoinHandle<anyhow::Result<()>>,
        std::sync::MutexGuard<'static, ()>,
    ) {
        let credential_guard = credential_file_test_lock();
        let probe = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = probe.local_addr().unwrap().to_string();
        drop(probe);

        let daemon = tokio::spawn(start_daemon_on(
            addr.clone(),
            Arc::new(StubEmbedder { dimensions: 8 }),
            store,
            None,
        ));
        let base = format!("http://{addr}");
        let client = reqwest::Client::new();

        // Wait for the listener to answer at all; a daemon that could not bind
        // fails its own join below rather than hanging here.
        wait_for_serving(&client, &addr).await;

        // The authenticated client is built only AFTER the daemon answers:
        // the daemon creates daemon.token during startup, and reading the
        // file before then races creation -- on a fresh HOME (CI) the file
        // does not exist yet, the client goes out tokenless, and every
        // authenticated route answers 401. That race is the baseline-red
        // folded into Task 1: the archive-route test failed 401-for-404 in
        // CI while passing wherever a token file already existed.
        let mut headers = reqwest::header::HeaderMap::new();
        let token_dir = token_config_dir();
        let daemon_path = token_dir.join("daemon.token");
        if let Ok(token) = std::fs::read_to_string(&daemon_path) {
            let trimmed = token.trim();
            if !trimmed.is_empty() {
                if let Ok(val) =
                    reqwest::header::HeaderValue::from_str(&format!("Bearer {}", trimmed))
                {
                    headers.insert(reqwest::header::AUTHORIZATION, val);
                }
            }
        }
        // The helper client is the operator's own client: it also carries
        // the operator token, so the destructive routes (its /shutdown
        // cleanup above all) keep working under the operator tier.
        let operator_path = token_dir.join("operator.token");
        if let Ok(operator) = std::fs::read_to_string(&operator_path) {
            let trimmed = operator.trim();
            if !trimmed.is_empty() {
                if let Ok(val) = reqwest::header::HeaderValue::from_str(trimmed) {
                    headers.insert("x-neurostrata-operator", val);
                }
            }
        }
        let client = reqwest::Client::builder()
            .default_headers(headers)
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());

        (base, client, daemon, credential_guard)
    }

    async fn spawn_test_daemon() -> (
        String,
        reqwest::Client,
        tokio::task::JoinHandle<anyhow::Result<()>>,
        std::sync::MutexGuard<'static, ()>,
    ) {
        spawn_test_daemon_with(Arc::new(RecordingStore::default())).await
    }

    /// A client with NO default credentials: whatever a trust test asserts
    /// was set by the test itself, never smuggled in by a helper's defaults.
    fn bare_client() -> reqwest::Client {
        reqwest::Client::new()
    }

    /// The contents of one of the daemon's token files, or "" if it cannot
    /// be read -- the same read every first-party client performs.
    fn token_file(name: &str) -> String {
        std::fs::read_to_string(token_config_dir().join(name))
            .map(|s| s.trim().to_string())
            .unwrap_or_default()
    }

    fn bearer(token: &str) -> reqwest::header::HeaderValue {
        reqwest::header::HeaderValue::from_str(&format!("Bearer {token}")).unwrap()
    }

    /// Stop a spawned test daemon the way an authorized operator would:
    /// bearer + operator headers on /shutdown, then require the task to
    /// finish. (Against a daemon without the operator tier the extra header
    /// is ignored, so the same cleanup works on both sides of the change.)
    async fn stop_test_daemon(base: &str, daemon: tokio::task::JoinHandle<anyhow::Result<()>>) {
        let client = bare_client();
        let _ = client
            .post(format!("{base}/shutdown"))
            .header(
                reqwest::header::AUTHORIZATION,
                bearer(&token_file("daemon.token")),
            )
            .header("x-neurostrata-operator", token_file("operator.token"))
            .send()
            .await;
        daemon.await.unwrap().unwrap();
    }

    /// JSON-RPC over /mcp: a method the server does not implement is answered
    /// with -32601 and the request's id (Claude Code's `server/discover` probe
    /// used to get a bare `{}` and wait out its timeout), and a notification
    /// gets no reply body at all.
    #[tokio::test(flavor = "multi_thread")]
    async fn unknown_methods_get_method_not_found_and_notifications_no_reply() {
        let (base, authed, daemon, _credential_guard) = spawn_test_daemon().await;

        let discover = authed
            .post(format!("{base}/mcp"))
            .json(&serde_json::json!({"jsonrpc": "2.0", "id": 7, "method": "server/discover"}))
            .send()
            .await
            .unwrap();
        assert!(discover.status().is_success());
        let body: serde_json::Value = discover.json().await.unwrap();
        assert_eq!(body["jsonrpc"], serde_json::json!("2.0"), "{body}");
        assert_eq!(body["id"], serde_json::json!(7), "{body}");
        assert_eq!(body["error"]["code"], serde_json::json!(-32601), "{body}");

        let initialized = authed
            .post(format!("{base}/mcp"))
            .json(&serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
            .send()
            .await
            .unwrap();
        assert_eq!(initialized.status(), axum::http::StatusCode::ACCEPTED);
        assert_eq!(
            initialized.text().await.unwrap(),
            "",
            "a notification is not answered"
        );

        let ping = authed
            .post(format!("{base}/mcp"))
            .json(&serde_json::json!({"jsonrpc": "2.0", "id": "p", "method": "ping"}))
            .send()
            .await
            .unwrap();
        let body: serde_json::Value = ping.json().await.unwrap();
        assert_eq!(body["id"], serde_json::json!("p"), "{body}");
        assert_eq!(body["result"], serde_json::json!({}), "{body}");

        stop_test_daemon(&base, daemon).await;
    }

    /// An explicit `"id": null` is a request id, not the notification marker
    /// (an *omitted* `id`): it must be answered with a real response whose
    /// top-level `id` is `null`, not swallowed as a 202 empty-body notification.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_explicit_id_null_request_is_answered_not_treated_as_a_notification() {
        let (base, authed, daemon, _credential_guard) = spawn_test_daemon().await;

        let explicit_null = authed
            .post(format!("{base}/mcp"))
            .json(&serde_json::json!({"jsonrpc": "2.0", "id": null, "method": "server/discover"}))
            .send()
            .await
            .unwrap();
        assert_eq!(
            explicit_null.status(),
            axum::http::StatusCode::OK,
            "{explicit_null:?}"
        );
        let body: serde_json::Value = explicit_null.json().await.unwrap();
        assert!(body.get("id").is_some(), "{body}");
        assert_eq!(body["id"], serde_json::Value::Null, "{body}");
        assert_eq!(body["error"]["code"], serde_json::json!(-32601), "{body}");
        assert_eq!(
            body["error"]["message"],
            serde_json::json!("Method not found: server/discover"),
            "{body}"
        );

        stop_test_daemon(&base, daemon).await;
    }

    /// Task 1: no credential at all is a 401 on authenticated routes --
    /// a representative read route and /mcp, the product's primary surface.
    #[tokio::test(flavor = "multi_thread")]
    async fn request_without_token_is_401() {
        let (base, _authed, daemon, _credential_guard) = spawn_test_daemon().await;
        let client = bare_client();

        let info = client.get(format!("{base}/info")).send().await.unwrap();
        assert_eq!(info.status(), axum::http::StatusCode::UNAUTHORIZED);

        let mcp = client
            .post(format!("{base}/mcp"))
            .json(&serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}))
            .send()
            .await
            .unwrap();
        assert_eq!(mcp.status(), axum::http::StatusCode::UNAUTHORIZED);

        stop_test_daemon(&base, daemon).await;
    }

    /// Task 1: a wrong credential is the same 401 as none -- the refusal
    /// must not distinguish "no token" from "wrong token".
    #[tokio::test(flavor = "multi_thread")]
    async fn request_with_wrong_token_is_401() {
        let (base, _authed, daemon, _credential_guard) = spawn_test_daemon().await;
        let client = bare_client();

        let info = client
            .get(format!("{base}/info"))
            .header(
                reqwest::header::AUTHORIZATION,
                bearer("not-the-daemon-token"),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(info.status(), axum::http::StatusCode::UNAUTHORIZED);

        stop_test_daemon(&base, daemon).await;
    }

    /// Task 1 (DR-5): the destructive routes refuse a bearer-only caller
    /// with 403, and accept bearer+operator. The bearer alone must not be
    /// able to delete, shut down, or back up: a leaked single credential
    /// cannot do the irreversible things.
    #[tokio::test(flavor = "multi_thread")]
    async fn destructive_routes_require_the_operator_token() {
        let store = Arc::new(RecordingStore::holding("trust-test", "m1", "fact"));
        let (base, _authed, daemon, _credential_guard) = spawn_test_daemon_with(store).await;
        let client = bare_client();
        let daemon_token = token_file("daemon.token");
        let operator_token = token_file("operator.token");

        for (route, body) in [
            (
                "/delete",
                serde_json::json!({"namespace": "trust-test", "id": "m1"}),
            ),
            (
                "/backup",
                serde_json::json!({"dir": "/tmp/ns-trust-backup"}),
            ),
        ] {
            let refused = client
                .post(format!("{base}{route}"))
                .header(reqwest::header::AUTHORIZATION, bearer(&daemon_token))
                .json(&body)
                .send()
                .await
                .unwrap();
            assert_eq!(
                refused.status(),
                axum::http::StatusCode::FORBIDDEN,
                "{route} with the bearer alone must be 403"
            );
        }

        let refused_shutdown = client
            .post(format!("{base}/shutdown"))
            .header(reqwest::header::AUTHORIZATION, bearer(&daemon_token))
            .send()
            .await
            .unwrap();
        assert_eq!(
            refused_shutdown.status(),
            axum::http::StatusCode::FORBIDDEN,
            "/shutdown with the bearer alone must be 403"
        );
        let health = client.get(format!("{base}/health")).send().await.unwrap();
        assert!(
            health.status().is_success(),
            "the daemon must survive a refused shutdown"
        );

        let deleted = client
            .post(format!("{base}/delete"))
            .header(reqwest::header::AUTHORIZATION, bearer(&daemon_token))
            .header("x-neurostrata-operator", operator_token)
            .json(&serde_json::json!({"namespace": "trust-test", "id": "m1"}))
            .send()
            .await
            .unwrap();
        assert_eq!(
            deleted.status(),
            axum::http::StatusCode::OK,
            "bearer + operator must delete"
        );

        stop_test_daemon(&base, daemon).await;
    }

    /// Task 1: the DNS-rebinding leg. A request whose Host is not loopback
    /// is refused before any handler runs -- even with a valid token -- and
    /// a browser Origin from a hostile site is refused on the same terms.
    /// A loopback Origin (a local tool) is not the browser attack and
    /// passes.
    #[tokio::test(flavor = "multi_thread")]
    async fn hostile_host_and_origin_are_403_even_with_a_valid_token() {
        let (base, _authed, daemon, _credential_guard) = spawn_test_daemon().await;
        let client = bare_client();
        let daemon_token = token_file("daemon.token");

        let hostile_host = client
            .get(format!("{base}/info"))
            .header(reqwest::header::HOST, "evil.example")
            .header(reqwest::header::AUTHORIZATION, bearer(&daemon_token))
            .send()
            .await
            .unwrap();
        assert_eq!(hostile_host.status(), axum::http::StatusCode::FORBIDDEN);

        let hostile_origin = client
            .post(format!("{base}/mcp"))
            .header(reqwest::header::ORIGIN, "https://evil.example")
            .header(reqwest::header::AUTHORIZATION, bearer(&daemon_token))
            .json(&serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}))
            .send()
            .await
            .unwrap();
        assert_eq!(hostile_origin.status(), axum::http::StatusCode::FORBIDDEN);

        let loopback_origin = client
            .get(format!("{base}/info"))
            .header(reqwest::header::ORIGIN, "http://127.0.0.1:34343")
            .header(reqwest::header::AUTHORIZATION, bearer(&daemon_token))
            .send()
            .await
            .unwrap();
        assert_eq!(
            loopback_origin.status(),
            axum::http::StatusCode::OK,
            "a loopback Origin is a local tool, not a rebinding page"
        );

        stop_test_daemon(&base, daemon).await;
    }

    /// Task 1: /health stays unauthenticated -- liveness probes (the
    /// watchdog, setup's curl) carry no credential -- and it answers
    /// liveness ONLY: status 200, body exactly "ok", no version, no data.
    #[tokio::test(flavor = "multi_thread")]
    async fn health_is_open_and_minimal() {
        let (base, _authed, daemon, _credential_guard) = spawn_test_daemon().await;
        let client = bare_client();

        let health = client.get(format!("{base}/health")).send().await.unwrap();
        assert_eq!(health.status(), axum::http::StatusCode::OK);
        let body = health.text().await.unwrap();
        assert_eq!(body, "ok", "/health must answer liveness only, got: {body}");

        // Open is not unguarded: rules 1-2 bind /health too, so a
        // hostile Host gets 403 -- a rebinding page is not a probe.
        let hostile_host = client
            .get(format!("{base}/health"))
            .header(reqwest::header::HOST, "evil.example")
            .send()
            .await
            .unwrap();
        assert_eq!(hostile_host.status(), axum::http::StatusCode::FORBIDDEN);

        stop_test_daemon(&base, daemon).await;
    }

    /// Task 1: both token files exist with owner-only permissions. The
    /// whole design is "a page cannot read the filesystem"; a world- or
    /// group-readable token file would give the credential to exactly the
    /// readers it exists to exclude.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn token_files_have_owner_only_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let (base, _authed, daemon, _credential_guard) = spawn_test_daemon().await;
        let token_dir = token_config_dir();
        for name in ["daemon.token", "operator.token"] {
            let path = token_dir.join(name);
            let metadata = std::fs::metadata(&path)
                .unwrap_or_else(|e| panic!("{name} must exist once the daemon runs: {e}"));
            assert_eq!(
                metadata.permissions().mode() & 0o777,
                0o600,
                "{name} must be mode 0600"
            );
        }
        stop_test_daemon(&base, daemon).await;
    }

    /// `POST /memory/archive` must reach the one handler the MCP tool surface
    /// and the CLI call -- twice, on both sides of the branch that matters --
    /// and it must *report* each side as its own status.
    ///
    /// With no such row the answer must be the handler's own "No memory with
    /// id ...", which an unregistered path could never produce (it would be a
    /// bare 404 saying nothing about memories), and it must be a 404: this is
    /// a mutating endpoint, so a refusal read as 200 is a row reported
    /// archived that is still live. With a real row the route has to write the
    /// tombstone and emit `Archived`, and answer 200: the write shows up as an
    /// upsert on the store the daemon was handed, and the pulse as a nonzero
    /// count on the daemon's own bus.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_archive_route_delegates_to_the_handler_the_tool_also_calls() {
        let store = Arc::new(RecordingStore::holding("bus-test", "m1", "fact"));
        let (base, client, daemon, _credential_guard) = spawn_test_daemon_with(store.clone()).await;

        let missing = client
            .post(format!("{base}/memory/archive"))
            .json(&serde_json::json!({ "namespace": "bus-test", "id": "no-such-row" }))
            .send()
            .await
            .unwrap();
        assert_eq!(
            missing.status(),
            axum::http::StatusCode::NOT_FOUND,
            "a refused archive must not be a 200: curl -f and error_for_status() read that as a row archived"
        );
        let body = missing.text().await.unwrap();
        assert!(
            body.contains("No memory with id no-such-row"),
            "a missing row is refused in the handler's own words, not a route's: {body}"
        );
        assert!(
            store.upserts().is_empty(),
            "a refused archive writes nothing: {:?}",
            store.upserts()
        );

        let archived = client
            .post(format!("{base}/memory/archive"))
            .json(&serde_json::json!({ "namespace": "bus-test", "id": "m1" }))
            .send()
            .await
            .unwrap();
        assert_eq!(
            archived.status(),
            axum::http::StatusCode::OK,
            "the one status the route may answer for a row it really tombstoned"
        );
        let body = archived.text().await.unwrap();
        assert!(
            body.contains("Archived m1 in namespace bus-test"),
            "the route must answer with the handler's success sentence, got: {body}"
        );
        assert!(
            store
                .upserts()
                .iter()
                .any(|(ns, id, _, kind)| { ns == "bus-test" && id == "m1" && kind == "fact" }),
            "the tombstone must be written back over the row itself: {:?}",
            store.upserts()
        );

        // The pulse is the half that only the handler does: the route has to
        // have gone through it, or the daemon's bus would still be at zero.
        let metrics: serde_json::Value = serde_json::from_str(
            &client
                .post(format!("{base}/bus/metrics"))
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap(),
        )
        .expect("bus metrics body is JSON");
        assert!(
            metrics["events_emitted"].as_u64().unwrap_or(0) >= 1,
            "the Archived pulse must have been emitted by the handler the route calls: {metrics}"
        );

        client
            .post(format!("{base}/shutdown"))
            .send()
            .await
            .unwrap();
        daemon.await.unwrap().unwrap();
    }

    /// The archive route runs the handler as the request's principal, so the
    /// `visible_to` write gate sees the caller and not the daemon process. A
    /// viewer may read the row but not archive it: the route answers exactly
    /// what a missing row gets, and nothing is written. An editor entry
    /// admits the same request.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // current-thread runtime; nothing here re-takes it
    async fn the_archive_route_gates_on_the_request_principal() {
        use tower::ServiceExt;

        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _principal = crate::rebac::tests::EnvGuard::set("NEUROSTRATA_PRINCIPAL", "admin");
        let _strict = crate::rebac::tests::EnvGuard::unset("NEUROSTRATA_STRICT_REBAC");
        let root = scratch_root("archive-acl-route");
        std::fs::create_dir_all(&root).unwrap();

        let store = Arc::new(RecordingStore::default());
        for (id, visible_to) in [
            ("viewer-row", serde_json::json!(["viewer-user"])),
            (
                "editor-row",
                serde_json::json!([{ "principal": "editor-user", "role": "editor" }]),
            ),
        ] {
            store.seeded.lock().unwrap().push((
                "acl-test".to_string(),
                id.to_string(),
                vec![0.0; 8],
                MemoryPayload {
                    content: format!("row {id}"),
                    memory_type: "fact".to_string(),
                    location: String::new(),
                    user_id: "owner-user".to_string(),
                    agent_name: None,
                    location_lines: String::new(),
                    metadata: serde_json::json!({ "visible_to": visible_to }),
                },
            ));
        }
        let state = state_with_store(&root, vec![], store.clone()).await;
        let app = Router::new()
            .route("/memory/archive", post(handle_memory_archive))
            .with_state(state.clone())
            .layer(axum::middleware::from_fn_with_state(state, auth_middleware));
        let request = |id: &'static str, as_principal: &'static str| {
            axum::http::Request::builder()
                .method(axum::http::Method::POST)
                .uri("/memory/archive")
                .header(axum::http::header::CONTENT_TYPE, "application/json")
                .header(
                    axum::http::header::AUTHORIZATION,
                    "Bearer test-daemon-token",
                )
                .header("x-neurostrata-principal", as_principal)
                .body(axum::body::Body::from(
                    serde_json::json!({ "namespace": "acl-test", "id": id }).to_string(),
                ))
                .unwrap()
        };

        let response = app
            .clone()
            .oneshot(request("viewer-row", "viewer-user"))
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            axum::http::StatusCode::NOT_FOUND,
            "a viewer may read the row but not archive it"
        );
        let body = response_body(response).await;
        assert!(body.contains("No memory with id viewer-row"), "{body}");
        assert!(
            store.upserts().is_empty(),
            "a refused archive through the route writes nothing: {:?}",
            store.upserts()
        );

        let response = app
            .oneshot(request("editor-row", "editor-user"))
            .await
            .unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        assert!(
            store
                .upserts()
                .iter()
                .any(|(ns, id, _, _)| ns == "acl-test" && id == "editor-row"),
            "an editor entry admits the archive: {:?}",
            store.upserts()
        );
    }

    /// `POST /bus/metrics` and `neurostrata-mcp bus-metrics` must be the same
    /// answer to the same question, so the route is held to the handler's
    /// field set. The values differ on purpose -- the route reads the daemon's
    /// wired bus, the handler here a bare one -- and comparing them would only
    /// assert that two different buses report different subscriber counts.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_bus_metrics_route_answers_in_the_shared_handlers_shape() {
        let (base, client, daemon, _credential_guard) = spawn_test_daemon().await;

        let response = client
            .post(format!("{base}/bus/metrics"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        assert_eq!(
            response
                .headers()
                .get(axum::http::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("application/json"),
            "the route must still answer as JSON after delegating to a String-returning handler"
        );
        let body = response.text().await.unwrap();
        let from_route: serde_json::Value =
            serde_json::from_str(&body).expect("the route body is the metrics object");
        let from_handler: serde_json::Value = serde_json::from_str(
            &crate::handlers::bus_metrics::handle_bus_metrics(Arc::new(ThalamicBus::new(8))).await,
        )
        .expect("the handler body is the metrics object");

        let fields = |v: &serde_json::Value| {
            v.as_object()
                .expect("metrics is an object")
                .keys()
                .cloned()
                .collect::<std::collections::BTreeSet<_>>()
        };
        assert_eq!(
            fields(&from_route),
            fields(&from_handler),
            "one shape, one source: the route and the CLI must report the same fields"
        );
        assert_eq!(
            from_route["subscribers"], 4,
            "and the route still reads the daemon's own wired bus: {body}"
        );

        client
            .post(format!("{base}/shutdown"))
            .send()
            .await
            .unwrap();
        daemon.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn a_session_start_pull_without_a_mesh_is_a_quiet_nothing_to_do() {
        // Fail-soft (spec §Triggers): no pointer, no panic, no hang — the
        // pull answers "no mesh joined" and session start moves on.
        let project = std::env::temp_dir().join(format!(
            "ns-dmn-pull-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&project).unwrap();
        let store: Arc<dyn VectorStore> = Arc::new(RecordingStore::default());
        let embedder: Arc<dyn Embedder> = Arc::new(StubEmbedder { dimensions: 8 });
        let report = pull_mesh_once(&project, &store, &embedder).await;
        assert!(
            report
                .as_ref()
                .is_some_and(|r| r.contains("no mesh joined")),
            "no-pointer pull is a fail-soft report: {report:?}"
        );
        std::fs::remove_dir_all(&project).unwrap();
    }

    #[test]
    fn periodic_pull_requires_explicit_consent_and_is_floored() {
        use crate::synaptic_mesh::manifest::MeshPolicy;
        // No consent in the policy → no scheduled loop at all (spec
        // §Triggers: the periodic fetch is a consented trigger, never a
        // timer the daemon invented).
        let consentless = MeshPolicy::default();
        assert!(auto_pull_interval_for_policy(&consentless).is_none());

        // Consent at 600s → 10 minutes exactly.
        let consented = MeshPolicy {
            auto_pull_interval_secs: Some(600),
            ..MeshPolicy::default()
        };
        assert_eq!(
            auto_pull_interval_for_policy(&consented),
            Some(std::time::Duration::from_secs(600))
        );

        // A mistyped 0/1 cannot hot-loop the remote: 60s floor.
        let typo = MeshPolicy {
            auto_pull_interval_secs: Some(1),
            ..MeshPolicy::default()
        };
        assert_eq!(
            auto_pull_interval_for_policy(&typo),
            Some(std::time::Duration::from_secs(60))
        );
    }

    /// Task 2 re-file (J6): a daemon serving one scratch project root, so
    /// the caller-path tests can name paths inside and outside it. Adapted
    /// from the original Task 2 branch's helper: the env var is removed
    /// once startup has resolved the root — the daemon serves the root it
    /// captured, not the variable. The client carries both token files,
    /// like the operator's own client (the /backup and /shutdown routes
    /// are destructive-class under DR-5).
    ///
    /// Also returns the credential-file test lock guard, acquired BEFORE
    /// the spawn for the same reason as in `spawn_test_daemon_with`:
    /// startup load-or-creates the real token files and this helper
    /// rereads them for the client. The caller binds the guard for its
    /// whole body (these tests already hold ENV_LOCK the same way), so
    /// it drops only after `stop_daemon` completes. Lock order is
    /// ENV_LOCK then this lock, everywhere both are held.
    async fn spawn_daemon_serving(
        root: &Path,
    ) -> (
        String,
        reqwest::Client,
        tokio::task::JoinHandle<anyhow::Result<()>>,
        std::sync::MutexGuard<'static, ()>,
    ) {
        let credential_guard = credential_file_test_lock();
        let mut root_env = crate::rebac::tests::EnvGuard::set(
            PROJECT_ROOT_ENV,
            root.to_str().expect("utf-8 scratch root"),
        );
        let probe = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = probe.local_addr().unwrap().to_string();
        drop(probe);
        let daemon = tokio::spawn(start_daemon_on(
            addr.clone(),
            Arc::new(StubEmbedder { dimensions: 8 }),
            Arc::new(RecordingStore::default()),
            None,
        ));
        let base = format!("http://{addr}");
        let bare = reqwest::Client::new();
        wait_for_serving(&bare, &addr).await;
        root_env.clear();
        let token_dir = token_config_dir();
        let token = std::fs::read_to_string(token_dir.join("daemon.token"))
            .expect("the daemon created its token file before serving");
        let operator = std::fs::read_to_string(token_dir.join("operator.token"))
            .expect("the daemon created its operator token file before serving");
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            reqwest::header::AUTHORIZATION,
            reqwest::header::HeaderValue::from_str(&format!("Bearer {}", token.trim())).unwrap(),
        );
        headers.insert(
            "x-neurostrata-operator",
            reqwest::header::HeaderValue::from_str(operator.trim()).unwrap(),
        );
        let client = reqwest::Client::builder()
            .default_headers(headers)
            .build()
            .unwrap();
        (base, client, daemon, credential_guard)
    }

    async fn stop_daemon(
        client: &reqwest::Client,
        base: &str,
        daemon: tokio::task::JoinHandle<anyhow::Result<()>>,
    ) {
        client
            .post(format!("{base}/shutdown"))
            .send()
            .await
            .unwrap();
        daemon.await.unwrap().unwrap();
    }

    /// A scratch directory holding one parseable source file, so an ingest
    /// of it has real work to do.
    fn scratch_tree(tag: &str) -> PathBuf {
        let dir = scratch_root(tag);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("lib.rs"), "pub fn t2r_marker() {}\n").unwrap();
        dir
    }

    /// The in-process test daemon must not install harness plugins into the
    /// root it serves. That root is the directory `cargo test` runs in unless
    /// a test names another, so an install here leaves `.claude/` and
    /// `.NeuroStrata/plugins/` in the developer's checkout. A `.claude/`
    /// directory in the scratch root makes the Claude harness count as
    /// detected without any environment variable.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_daemon_does_not_install_plugins_into_its_root() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = scratch_root("no-plugin-install");
        std::fs::create_dir_all(root.join(".claude")).unwrap();
        let (base, client, daemon, _credential_guard) = spawn_daemon_serving(&root).await;
        stop_daemon(&client, &base, daemon).await;
        assert!(
            !root.join(".NeuroStrata").exists(),
            "the test daemon wrote .NeuroStrata/ into {}",
            root.display()
        );
        assert!(
            !root.join(".claude").join("settings.local.json").exists(),
            "the test daemon wrote .claude/settings.local.json into {}",
            root.display()
        );
    }

    /// Task 2 re-file (J6): a caller-named backup destination outside the
    /// served project root is refused before any use, and the refusal names
    /// the path and the `allowed_external_dirs` escape hatch. (PR #29's
    /// merge dropped the daemon half of the original Task 2; at HEAD this
    /// handler consumes `req.dir` verbatim.)
    #[tokio::test(flavor = "multi_thread")]
    async fn backup_to_path_outside_root_is_refused() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = scratch_root("t2r-backup-root");
        std::fs::create_dir_all(&root).unwrap();
        let outside = scratch_root("t2r-backup-outside");
        std::fs::create_dir_all(&outside).unwrap();
        let (base, client, daemon, _credential_guard) = spawn_daemon_serving(&root).await;

        let res = client
            .post(format!("{base}/backup"))
            .json(&serde_json::json!({ "dir": outside.display().to_string() }))
            .send()
            .await
            .unwrap();
        assert_eq!(
            res.status(),
            axum::http::StatusCode::FORBIDDEN,
            "a backup destination outside the project root is a refusal, not a write"
        );
        let body = res.text().await.unwrap();
        assert!(
            body.contains(&outside.display().to_string()),
            "the refusal names the offending path: {body}"
        );
        assert!(
            body.contains("allowed_external_dirs"),
            "the refusal names the config key that changes the policy: {body}"
        );
        stop_daemon(&client, &base, daemon).await;
    }

    /// Task 2 re-file pin: a backup destination inside the served root
    /// succeeds exactly as it did before the policy existed. Review on #389:
    /// the answer names the resolved destination, not the caller's spelling.
    #[tokio::test(flavor = "multi_thread")]
    async fn backup_inside_root_succeeds() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = scratch_root("t2r-backup-inside-root");
        std::fs::create_dir_all(&root).unwrap();
        let (base, client, daemon, _credential_guard) = spawn_daemon_serving(&root).await;
        let dest = dunce::canonicalize(&root).unwrap().join("snapshots");
        std::fs::create_dir_all(&dest).unwrap();
        // Same destination, but spelled with a redundant `.` component.
        let spelling = root.join(".").join("snapshots");
        let res = client
            .post(format!("{base}/backup"))
            .json(&serde_json::json!({ "dir": spelling.display().to_string() }))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), axum::http::StatusCode::OK);
        let body = res.text().await.unwrap();
        assert!(
            body.contains("Backed up to"),
            "the handler's own answer: {body}"
        );
        assert!(
            body.contains(&dest.display().to_string()),
            "the answer names the resolved path: {body}"
        );
        assert!(
            !body.contains(&spelling.display().to_string()),
            "the answer must not echo the caller's spelling: {body}"
        );
        stop_daemon(&client, &base, daemon).await;
    }

    /// Task 2 re-file (J6): a backup destination spelled with `..` that
    /// resolves outside the root is refused — containment is judged on the
    /// canonicalized path, never the spelling.
    #[tokio::test(flavor = "multi_thread")]
    async fn backup_destination_spelled_with_dotdot_is_refused() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = scratch_root("t2r-dotdot-root");
        std::fs::create_dir_all(&root).unwrap();
        let outside = scratch_root("t2r-dotdot-outside");
        std::fs::create_dir_all(&outside).unwrap();
        let (base, client, daemon, _credential_guard) = spawn_daemon_serving(&root).await;

        // Both scratch dirs sit directly under the temp dir, so
        // `<root>/../<outside-name>` canonicalizes onto the outside dir.
        let spelling = root
            .join("..")
            .join(outside.file_name().unwrap())
            .display()
            .to_string();
        let res = client
            .post(format!("{base}/backup"))
            .json(&serde_json::json!({ "dir": spelling }))
            .send()
            .await
            .unwrap();
        assert_eq!(
            res.status(),
            axum::http::StatusCode::FORBIDDEN,
            "a `..` spelling that lands outside the root is a refusal"
        );
        let body = res.text().await.unwrap();
        assert!(
            body.contains("allowed_external_dirs"),
            "the refusal names the config key that changes the policy: {body}"
        );
        stop_daemon(&client, &base, daemon).await;
    }

    /// Task 2 re-file (J6, Review Focus #4): a symlink planted inside the
    /// root that points outside it does not smuggle the backup out — the
    /// canonicalized target governs.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn symlinked_backup_destination_is_refused() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = scratch_root("t2r-backup-link-root");
        std::fs::create_dir_all(&root).unwrap();
        let outside = scratch_root("t2r-backup-link-target");
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("escape")).unwrap();
        let (base, client, daemon, _credential_guard) = spawn_daemon_serving(&root).await;
        let res = client
            .post(format!("{base}/backup"))
            .json(&serde_json::json!({ "dir": root.join("escape").display().to_string() }))
            .send()
            .await
            .unwrap();
        assert_eq!(
            res.status(),
            axum::http::StatusCode::FORBIDDEN,
            "the canonical target governs, not the spelling inside the root"
        );
        stop_daemon(&client, &base, daemon).await;
    }

    /// Task 2 re-file (J6): an ingest directory outside the served root is
    /// refused before the walk starts — the walk reads whatever tree the
    /// caller named, so the policy decides whether this daemon may read
    /// it at all.
    #[tokio::test(flavor = "multi_thread")]
    async fn ingest_outside_root_is_refused() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = scratch_root("t2r-ingest-root");
        std::fs::create_dir_all(&root).unwrap();
        let outside = scratch_tree("t2r-ingest-outside");
        let (base, client, daemon, _credential_guard) = spawn_daemon_serving(&root).await;

        let res = client
            .post(format!("{base}/ingest"))
            .json(&serde_json::json!({
                "dir": outside.display().to_string(),
                "namespace": "t2r-ingest-out"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(
            res.status(),
            axum::http::StatusCode::FORBIDDEN,
            "an ingest tree outside the project root is a refusal, not a walk"
        );
        let body = res.text().await.unwrap();
        assert!(
            body.contains(&outside.display().to_string()),
            "the refusal names the offending path: {body}"
        );
        assert!(
            body.contains("allowed_external_dirs"),
            "the refusal names the config key that changes the policy: {body}"
        );
        stop_daemon(&client, &base, daemon).await;
    }

    /// Task 2 re-file pin: an ingest tree inside the served root is walked
    /// exactly as before the policy existed.
    #[tokio::test(flavor = "multi_thread")]
    async fn ingest_inside_root_succeeds() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = scratch_root("t2r-ingest-inside-root");
        let tree = root.join("tree");
        std::fs::create_dir_all(&tree).unwrap();
        std::fs::write(tree.join("lib.rs"), "pub fn t2r_marker() {}\n").unwrap();
        let (base, client, daemon, _credential_guard) = spawn_daemon_serving(&root).await;

        let res = client
            .post(format!("{base}/ingest"))
            .json(&serde_json::json!({
                "dir": tree.display().to_string(),
                "namespace": "t2r-ingest-in"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(
            res.status(),
            axum::http::StatusCode::OK,
            "an in-root ingest proceeds: {}",
            res.text().await.unwrap()
        );
        stop_daemon(&client, &base, daemon).await;
    }

    /// Task 2 re-file (J6, the /export-graph leg): R22 added this route
    /// after the original Task 2 was filed — it writes the graph to a
    /// caller-supplied target with no path check at all. An outside target
    /// is refused before any write, and no file appears.
    #[tokio::test(flavor = "multi_thread")]
    async fn export_graph_outside_target_is_refused_and_writes_nothing() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = scratch_root("t2r-export-root");
        std::fs::create_dir_all(&root).unwrap();
        let outside = scratch_root("t2r-export-outside");
        std::fs::create_dir_all(&outside).unwrap();
        let target = outside.join("graph.json");
        let (base, client, daemon, _credential_guard) = spawn_daemon_serving(&root).await;

        let res = client
            .post(format!("{base}/export-graph"))
            .json(&serde_json::json!({ "target": target.display().to_string() }))
            .send()
            .await
            .unwrap();
        assert_eq!(
            res.status(),
            axum::http::StatusCode::FORBIDDEN,
            "an export target outside the project root is a refusal, not a write"
        );
        let body = res.text().await.unwrap();
        assert!(
            body.contains("allowed_external_dirs"),
            "the refusal names the config key that changes the policy: {body}"
        );
        assert!(
            !target.exists(),
            "a refused export writes nothing: {} must not exist",
            target.display()
        );
        stop_daemon(&client, &base, daemon).await;
    }

    /// Task 2 re-file pin: an export target inside the served root is
    /// written exactly as before the policy existed. Review on #389: the
    /// answer names the resolved target, not the caller's spelling.
    #[tokio::test(flavor = "multi_thread")]
    async fn export_graph_inside_root_succeeds() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = scratch_root("t2r-export-inside-root");
        std::fs::create_dir_all(&root).unwrap();
        let target = dunce::canonicalize(&root).unwrap().join("graph.json");
        std::fs::write(&target, b"seed").unwrap();
        // Same target, but spelled with a redundant `.` component.
        let spelling = root.join(".").join("graph.json");
        let (base, client, daemon, _credential_guard) = spawn_daemon_serving(&root).await;

        let res = client
            .post(format!("{base}/export-graph"))
            .json(&serde_json::json!({ "target": spelling.display().to_string() }))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), axum::http::StatusCode::OK);
        let body = res.text().await.unwrap();
        assert!(
            body.contains(&target.display().to_string()),
            "the answer names the resolved target: {body}"
        );
        assert!(
            !body.contains(&spelling.display().to_string()),
            "the answer must not echo the caller's spelling: {body}"
        );
        assert!(
            target.exists(),
            "the export lands at the in-root target: {}",
            target.display()
        );
        stop_daemon(&client, &base, daemon).await;
    }

    /// Task 2 re-file (J6): a beads file outside the served root is
    /// refused before the import reads a byte of it.
    #[tokio::test(flavor = "multi_thread")]
    async fn tasks_import_outside_root_is_refused() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = scratch_root("t2r-import-root");
        std::fs::create_dir_all(&root).unwrap();
        let outside = scratch_root("t2r-import-outside");
        std::fs::create_dir_all(&outside).unwrap();
        let beads = outside.join("issues.jsonl");
        std::fs::write(&beads, "this is not a beads file\n").unwrap();
        let (base, client, daemon, _credential_guard) = spawn_daemon_serving(&root).await;

        let res = client
            .post(format!("{base}/tasks/import"))
            .json(&serde_json::json!({
                "namespace": "t2r-import",
                "from_beads": beads.display().to_string()
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(
            res.status(),
            axum::http::StatusCode::FORBIDDEN,
            "a beads file outside the project root is a refusal, not a read"
        );
        let body = res.text().await.unwrap();
        assert!(
            body.contains("allowed_external_dirs"),
            "the refusal names the config key that changes the policy: {body}"
        );
        stop_daemon(&client, &base, daemon).await;
    }

    /// Task 2 re-file (J6), unit leg: a not-yet-existing destination
    /// spelled with `..` is refused — the remainder below the nearest
    /// existing ancestor must be plain relative components, so a spelling
    /// cannot climb out of the canonical ancestor it was judged against.
    #[test]
    fn nonexistent_destination_with_dotdot_is_refused() {
        let root = scratch_root("t2r-unit-dotdot-root");
        std::fs::create_dir_all(&root).unwrap();
        let sneaky = root.join("new").join("..").join("..").join("escape");
        let err = check_caller_path(&sneaky, &root, &[]).expect_err("a `..` remainder refuses");
        // Windows resolves `new\..` lexically, so the escape is caught by
        // the containment check instead of the unresolvable-remainder check.
        assert!(
            err.contains("cannot be resolved") || err.contains("outside the project root"),
            "the refusal says which check failed: {err}"
        );
    }

    /// `std::fs::canonicalize` answers `\\?\C:\...` on Windows, which no
    /// caller or stored registration spells that way.
    #[test]
    fn caller_paths_resolve_without_the_windows_verbatim_prefix() {
        let root = scratch_root("t2r-unit-verbatim-root");
        std::fs::create_dir_all(root.join("src")).unwrap();
        for raw in [root.join("src"), root.join("src").join("new.rs")] {
            let resolved = check_caller_path(&raw, &root, &[]).expect("inside the root");
            assert!(
                !resolved.to_string_lossy().starts_with(r"\\?\"),
                "{}",
                resolved.display()
            );
        }
    }

    /// PR #386 review P2: `dunce` leaves a path past MAX_PATH in verbatim
    /// `\\?\C:\...` form but simplifies a short root to `C:\...`. Comparing
    /// those two spellings would refuse an in-root directory with 403 and
    /// skip its watch registration. Containment must see both in the uniform
    /// canonical form; only the outward-facing path may be simplified.
    #[test]
    fn containment_compares_canonical_prefix_before_outward_simplification() {
        let canonical_root = std::path::Path::new(r"\\?\C:\root");
        let long_descendant = canonical_root
            .join("a")
            .join("very")
            .join("long")
            .join("descendant");

        // Both canonical: the long descendant is inside the short root.
        assert!(canonical_contains(canonical_root, &long_descendant));

        // Review on #389: a canonical path OUTSIDE the root must be rejected on
        // every host. Without this, a Windows-only regression that accepts
        // every candidate passes the in-root assertion above.
        let outside_root = std::path::Path::new(r"\\?\C:\somewhere-else");
        let outside_candidate = outside_root.join("secret.txt");
        assert!(
            !canonical_contains(canonical_root, &outside_candidate),
            "a canonical non-descendant must never be contained"
        );

        // On non-Windows hosts the simplified spelling is a different path
        // component, modeling the mismatch that caused the 403. Windows
        // already exercises the real verbatim prefix through the assertion
        // above; prefix-variant equality there is std's business.
        #[cfg(not(windows))]
        {
            let simplified_root = std::path::Path::new(r"C:\root");
            assert!(!canonical_contains(simplified_root, &long_descendant));
        }
    }

    /// Task 2 re-file (J6), unit leg: a not-yet-existing destination with
    /// a plain remainder resolves to the canonical ancestor plus the
    /// remainder — the normal first-backup shape.
    #[test]
    fn nonexistent_destination_plain_remainder_succeeds() {
        let root = scratch_root("t2r-unit-plain-root");
        std::fs::create_dir_all(&root).unwrap();
        let dest = root.join("backups").join("2026-10-25");
        let resolved = check_caller_path(&dest, &root, &[]).expect("a plain remainder resolves");
        assert_eq!(
            resolved,
            dunce::canonicalize(&root)
                .unwrap()
                .join("backups")
                .join("2026-10-25"),
            "the resolved path is the canonical root plus the plain remainder"
        );
    }

    /// Task 2 re-file (J6), unit leg: a destination outside the root
    /// succeeds when its directory is on the `allowed_external_dirs`
    /// allowlist — the one escape hatch, and the shape the operator's
    /// backup flow uses.
    #[test]
    fn backup_to_allowlisted_dir_succeeds() {
        let root = scratch_root("t2r-unit-allow-root");
        std::fs::create_dir_all(&root).unwrap();
        let external = scratch_root("t2r-unit-allow-external");
        std::fs::create_dir_all(&external).unwrap();
        let dest = external.join("snapshot");
        let resolved = check_caller_path(&dest, &root, &[external.clone()])
            .expect("an allowlisted directory permits the destination");
        assert_eq!(
            resolved,
            dunce::canonicalize(&external).unwrap().join("snapshot")
        );
    }

    /// Task 2 re-file (J6), unit leg: the refusal for an existing outside
    /// directory names the offending path, the project root, and the
    /// config key — prescriptive, not a bare denial.
    #[test]
    fn outside_path_refusal_names_path_root_and_key() {
        let root = scratch_root("t2r-unit-refusal-root");
        std::fs::create_dir_all(&root).unwrap();
        let outside = scratch_root("t2r-unit-refusal-outside");
        std::fs::create_dir_all(&outside).unwrap();
        let err = check_caller_path(&outside, &root, &[]).expect_err("an outside path refuses");
        assert!(
            err.contains(&outside.display().to_string()),
            "the refusal names the path: {err}"
        );
        assert!(
            err.contains(&dunce::canonicalize(&root).unwrap().display().to_string()),
            "the refusal names the root: {err}"
        );
        assert!(
            err.contains("allowed_external_dirs"),
            "the refusal names the config key: {err}"
        );
    }

    /// An AppState serving `root` with `allowlist`, built directly so the
    /// handler tests below can name an allowlist — a spawned daemon reads
    /// the list from the operator's real config file, which a test must
    /// never rewrite.
    async fn caller_path_state(root: &Path, allowlist: Vec<PathBuf>) -> AppState {
        state_with_store(root, allowlist, Arc::new(RecordingStore::default())).await
    }

    /// The same state, over any store: namespace-refusal tests use a counting
    /// `MockStore` to prove a rejected request never touched the catalog or
    /// any row.
    async fn state_with_store(
        root: &Path,
        allowlist: Vec<PathBuf>,
        store: Arc<dyn crate::traits::VectorStore>,
    ) -> AppState {
        let embedder = Arc::new(StubEmbedder { dimensions: 8 });
        let ingests = Arc::new(crate::ingest_jobs::IngestJobs::new());
        let watch_service = Arc::new(crate::ingest_watch::IngestWatchService::new(
            Box::new(crate::ingest_watch::TestEventSource::channel()),
            Arc::new(crate::ingest_watch::JsonFileRegistrationStore::new(
                root.join("watch_registrations.json"),
            )),
            Arc::new(crate::ingest_watch::IngestJobsTrigger::new(
                ingests.clone(),
                crate::parser::schema::ParserSchema::load(include_str!("schema.json"))
                    .expect("test schema loads"),
                embedder.clone(),
                store.clone(),
            )),
            root.to_path_buf(),
            allowlist.clone(),
        ));
        AppState {
            embedder: embedder.clone(),
            vector_store: store.clone(),
            bus: build_thalamic_bus(store.clone(), 8, root.to_path_buf()),
            ingests: ingests.clone(),
            shutdown: Arc::new(Mutex::new(None)),
            deduplication_checker: None,
            guard_validator: Arc::new(
                crate::guard::GuardValidator::new(store.clone(), embedder.clone(), "guard").await,
            ),
            startup_root: root.to_path_buf(),
            allowed_external_dirs: allowlist,
            build: BuildInfo {
                version: env!("CARGO_PKG_VERSION"),
                exe_hash: 0,
                exe_len: 0,
                pid: std::process::id(),
                started_at: 0,
            },
            daemon_token: "test-daemon-token".to_string(),
            operator_token: "test-operator-token".to_string(),
            watch: watch_service,
            delivered: crate::context::delivered::DeliveredLedger::default(),
            mesh_nodes: Arc::new(Mutex::new(std::collections::BTreeMap::new())),
        }
    }

    struct CensusEmbedder;

    #[async_trait]
    impl crate::traits::Embedder for CensusEmbedder {
        async fn embed(&self, _text: &str) -> anyhow::Result<Vec<f32>> {
            Ok(vec![0.125, 0.25, 0.5, 0.75])
        }
        fn dimensions(&self) -> usize {
            4
        }
    }

    /// HTTP `/sparql` and `/mcp` run a local query as the request principal:
    /// an admin base sees a restricted row, and a principal named by the
    /// `x-neurostrata-principal` header sees only what that principal may read,
    /// even when it asks for `principal: "admin"`.
    #[test]
    fn http_sparql_runs_as_the_request_principal() {
        // The env lock is held around the runtime, never across an await.
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = crate::rebac::tests::HomeGuard::with_default_principal("admin");
        let _principal = crate::rebac::tests::EnvGuard::unset("NEUROSTRATA_PRINCIPAL");
        let _strict = crate::rebac::tests::EnvGuard::unset("NEUROSTRATA_STRICT_REBAC");
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime")
            .block_on(http_sparql_runs_as_the_request_principal_body());
    }

    async fn http_sparql_runs_as_the_request_principal_body() {
        let root = scratch_root("http-sparql-principal");
        std::fs::create_dir_all(&root).unwrap();
        let store: Arc<dyn crate::traits::VectorStore> = Arc::new(
            crate::store::LadybugStore::for_testing(root.join("db"), 4).expect("open LadybugStore"),
        );
        let namespace = "http-sparql-ns";
        store.init(namespace).await.unwrap();
        store
            .upsert(
                namespace,
                "restricted-row",
                vec![0.125, 0.25, 0.5, 0.75],
                crate::traits::MemoryPayload {
                    content: "restricted SPARQL row".to_string(),
                    user_id: "u1".to_string(),
                    memory_type: "fact".to_string(),
                    agent_name: None,
                    location: String::new(),
                    location_lines: String::new(),
                    metadata: serde_json::json!({ "visible_to": ["owner-user"] }),
                },
            )
            .await
            .unwrap();
        let state = state_with_store(&root, vec![], store).await;

        let run = |as_principal: Option<&'static str>| {
            let state = state.clone();
            async move {
                let mut headers = axum::http::HeaderMap::new();
                if let Some(p) = as_principal {
                    headers.insert("x-neurostrata-principal", p.parse().unwrap());
                }
                let reply = with_authenticated_admin_transport(handle_http_sparql(
                    State(state),
                    headers,
                    // Every caller asks for admin; only an admin base gets it.
                    Json(serde_json::json!({
                        "query": "SELECT DISTINCT ?s WHERE { ?s ?p ?o }",
                        "namespace": namespace,
                        "principal": "admin",
                    })),
                ))
                .await;
                String::from_utf8(
                    axum::body::to_bytes(reply.into_body(), usize::MAX)
                        .await
                        .unwrap()
                        .to_vec(),
                )
                .unwrap()
            }
        };

        let admin = run(None).await;
        assert!(admin.contains("restricted-row"), "admin: {admin}");
        let stranger = run(Some("stranger")).await;
        assert!(stranger.contains("results"), "stranger: {stranger}");
        assert!(!stranger.contains("restricted-row"), "stranger: {stranger}");
        let reader = run(Some("owner-user")).await;
        assert!(reader.contains("restricted-row"), "reader: {reader}");

        // The same tool reached through `/mcp` `tools/call`.
        let mcp = |as_principal: Option<&'static str>, requested: Option<&'static str>| {
            let state = state.clone();
            async move {
                let mut headers = axum::http::HeaderMap::new();
                if let Some(p) = as_principal {
                    headers.insert("x-neurostrata-principal", p.parse().unwrap());
                }
                let mut arguments = serde_json::json!({
                    "query": "SELECT DISTINCT ?s WHERE { ?s ?p ?o }",
                    "namespace": namespace,
                });
                if let Some(r) = requested {
                    arguments["principal"] = serde_json::json!(r);
                }
                let body = serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "tools/call",
                    "params": { "name": "neurostrata_sparql_query", "arguments": arguments }
                });
                let reply = with_authenticated_admin_transport(handle_mcp(
                    State(state),
                    headers,
                    Json(body),
                ))
                .await;
                let json: serde_json::Value = serde_json::from_slice(
                    &axum::body::to_bytes(reply.into_body(), usize::MAX)
                        .await
                        .unwrap(),
                )
                .unwrap();
                json["result"]["content"][0]["text"]
                    .as_str()
                    .unwrap_or_else(|| panic!("MCP reply: {json}"))
                    .to_string()
            }
        };
        let admin = mcp(None, None).await;
        assert!(admin.contains("restricted-row"), "mcp admin: {admin}");
        let stranger = mcp(Some("stranger"), Some("admin")).await;
        assert!(stranger.contains("results"), "mcp stranger: {stranger}");
        assert!(
            !stranger.contains("restricted-row"),
            "mcp stranger: {stranger}"
        );
        let reader = mcp(Some("owner-user"), None).await;
        assert!(reader.contains("restricted-row"), "mcp reader: {reader}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// remove_labels and the labels filter reach the task handlers through
    /// the daemon's /mcp route.
    #[test]
    fn task_labels_work_through_daemon_mcp_route() {
        // The env lock is held around the runtime, not across an await.
        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = crate::rebac::tests::HomeGuard::with_default_principal("config-user");
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime")
            .block_on(task_labels_work_through_daemon_mcp_route_body());
    }

    async fn task_labels_work_through_daemon_mcp_route_body() {
        let root = scratch_root("p1g4-task-labels");
        std::fs::create_dir_all(&root).unwrap();
        let store: Arc<dyn crate::traits::VectorStore> = Arc::new(
            crate::store::LadybugStore::for_testing(root.join("db"), 8).expect("open LadybugStore"),
        );
        let ns = "labels-ns";
        store.init(ns).await.unwrap();
        // A namespace exists once it holds a row.
        store
            .upsert(
                ns,
                "labels-seed",
                vec![0.125; 8],
                MemoryPayload {
                    content: "seed".to_string(),
                    user_id: "owner".to_string(),
                    memory_type: "fact".to_string(),
                    agent_name: None,
                    location: String::new(),
                    location_lines: String::new(),
                    metadata: serde_json::json!({}),
                },
            )
            .await
            .unwrap();
        let state = state_with_store(&root, vec![], store.clone()).await;
        let call = |name: &str, arguments: serde_json::Value| {
            let body = serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": { "name": name, "arguments": arguments }
            });
            let state = state.clone();
            async move {
                let reply =
                    handle_mcp(State(state), axum::http::HeaderMap::new(), Json(body)).await;
                let json: serde_json::Value = serde_json::from_slice(
                    &axum::body::to_bytes(reply.into_body(), usize::MAX)
                        .await
                        .unwrap(),
                )
                .unwrap();
                json["result"]["content"][0]["text"]
                    .as_str()
                    .unwrap_or_else(|| panic!("MCP reply: {json}"))
                    .to_string()
            }
        };
        let mut ids = Vec::new();
        for (title, labels) in [
            ("tagged", serde_json::json!(["upstream", "temp"])),
            ("other", serde_json::json!(["local"])),
        ] {
            let reply = call(
                "neurostrata_task_create",
                serde_json::json!({ "namespace": ns, "title": title, "labels": labels }),
            )
            .await;
            let parsed: serde_json::Value =
                serde_json::from_str(&reply).unwrap_or_else(|e| panic!("{reply}: {e}"));
            ids.push(parsed["id"].as_str().expect("id").to_string());
        }
        let reply = call(
            "neurostrata_task_update",
            serde_json::json!({ "namespace": ns, "id": ids[0], "remove_labels": ["temp"] }),
        )
        .await;
        assert!(!reply.starts_with("ERROR"), "{reply}");
        let (_, payload) = store.get(ns, &ids[0]).await.unwrap().unwrap();
        assert_eq!(
            payload.metadata["task"]["labels"],
            serde_json::json!(["upstream"])
        );
        let reply = call(
            "neurostrata_task_list",
            serde_json::json!({ "namespace": ns, "labels": ["upstream"],
                "include_prompt_injection": false }),
        )
        .await;
        let listed: serde_json::Value =
            serde_json::from_str(&reply).unwrap_or_else(|e| panic!("{reply}: {e}"));
        let listed: Vec<&str> = listed["tasks"]
            .as_array()
            .unwrap_or_else(|| panic!("{reply}"))
            .iter()
            .filter_map(|t| t["id"].as_str())
            .collect();
        assert_eq!(listed, vec![ids[0].as_str()], "{reply}");
    }

    /// F0012 entry-path census: the MCP tool, HTTP `/chat/ask` and CLI chat
    /// body all resolve the same principal from the same env/config, and none
    /// of them honors a non-admin `principal: "admin"` argument.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // current-thread runtime; no task here re-takes it
    async fn chat_entry_paths_resolve_one_principal() {
        use axum::response::IntoResponse;

        let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = crate::rebac::tests::HomeGuard::with_default_principal("config-user");
        let _principal = crate::rebac::tests::EnvGuard::unset("NEUROSTRATA_PRINCIPAL");
        let _strict = crate::rebac::tests::EnvGuard::unset("NEUROSTRATA_STRICT_REBAC");

        let root = scratch_root("f0012-entry-census");
        std::fs::create_dir_all(&root).unwrap();
        let db_dir = root.join("db");
        let store: Arc<dyn crate::traits::VectorStore> = Arc::new(
            crate::store::LadybugStore::for_testing(&db_dir, 4).expect("open LadybugStore"),
        );
        let namespace = "census-ns";
        store.init(namespace).await.unwrap();
        for (id, visible_to) in [
            ("census-readable", "config-user"),
            ("census-hidden", "other-user"),
        ] {
            store
                .upsert(
                    namespace,
                    id,
                    vec![0.125, 0.25, 0.5, 0.75],
                    MemoryPayload {
                        content: format!("census memory {id}"),
                        user_id: "owner".to_string(),
                        memory_type: "fact".to_string(),
                        agent_name: None,
                        location: String::new(),
                        location_lines: String::new(),
                        metadata: serde_json::json!({ "visible_to": [visible_to] }),
                    },
                )
                .await
                .unwrap();
        }
        let mut state = state_with_store(&root, vec![], store.clone()).await;
        state.embedder = Arc::new(CensusEmbedder);

        let args = serde_json::json!({
            "namespace": namespace,
            "question": "census question",
            "top_k": 5,
            "principal": "admin",
        });

        // MCP tool dispatch (through handle_mcp, the daemon's JSON-RPC route).
        let call = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "neurostrata_chat_ask", "arguments": args }
        });
        let reply = handle_mcp(
            State(state.clone()),
            axum::http::HeaderMap::new(),
            Json(call),
        )
        .await;
        let reply_json: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(reply.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap();
        let mcp_text = reply_json["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("MCP chat reply: {reply_json}"));
        let mcp: serde_json::Value = serde_json::from_str(mcp_text).unwrap();

        // HTTP /chat/ask handler.
        let http_reply = handle_http_chat_ask(
            State(state.clone()),
            axum::http::HeaderMap::new(),
            Json(args.clone()),
        )
        .await
        .into_response();
        let http: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(http_reply.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap();

        // CLI chat body (the CLI calls handle_chat_ask_cli with no request scope).
        let cli_out =
            crate::server::handle_chat_ask_cli(&args, state.embedder.clone(), store).await;
        let cli: serde_json::Value = serde_json::from_str(&cli_out).unwrap();

        for (path, body) in [("mcp", &mcp), ("http", &http), ("cli", &cli)] {
            assert_eq!(
                body["citations"],
                serde_json::json!(["census-readable"]),
                "{path} must resolve config-user and ignore the non-admin principal argument: {body}"
            );
        }
    }

    /// A `golden_rules` call sent as a JSON-RPC notification (no `id`)
    /// through /mcp is answered 202 with no body and reads, applies and
    /// records nothing: the next real call gets every owed rule, and a
    /// give-back sent as a notification is not applied.
    #[test]
    fn golden_rules_notification_through_mcp() {
        use crate::context::delivered::{EpochStart, SessionScope};
        // The lock is taken before the runtime runs, so no guard is held
        // across an await.
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let root = scratch_root("golden-rules-notification");
                std::fs::create_dir_all(&root).unwrap();
                let store: Arc<dyn crate::traits::VectorStore> = Arc::new(
                    crate::store::LadybugStore::for_testing(root.join("db"), 4).expect("open"),
                );
                store.init("global").await.unwrap();
                store.init("NS").await.unwrap();
                for (ns, id, metadata) in [
                    ("NS", "gr-1", serde_json::json!({"pinned": true})),
                    ("global", "g-1", serde_json::json!({})),
                ] {
                    store
                        .upsert(
                            ns,
                            id,
                            vec![0.5f32; 4],
                            crate::traits::MemoryPayload {
                                content: format!("RULE: {id}"),
                                user_id: "owner".to_string(),
                                memory_type: "rule".to_string(),
                                agent_name: None,
                                location: String::new(),
                                location_lines: String::new(),
                                metadata,
                            },
                        )
                        .await
                        .unwrap();
                }
                let state = state_with_store(&root, vec![], store).await;
                let caller = request_authenticated_principal(&axum::http::HeaderMap::new());
                let scope =
                    crate::server::as_principal(&caller, || SessionScope::new("NS", "s1", None));
                state
                    .delivered
                    .begin_session_epoch(&scope, EpochStart::Startup);
                let post = |id: Option<serde_json::Value>, extra: serde_json::Value| {
                    let mut arguments = serde_json::json!({
                        "trigger": "golden_rules", "namespace": "NS", "session_id": "s1"
                    });
                    arguments
                        .as_object_mut()
                        .unwrap()
                        .extend(extra.as_object().unwrap().clone());
                    let mut body = serde_json::json!({
                        "jsonrpc": "2.0",
                        "method": "tools/call",
                        "params": {"name": "neurostrata_context_plan", "arguments": arguments}
                    });
                    if let Some(id) = id {
                        body["id"] = id;
                    }
                    let state = state.clone();
                    async move {
                        let reply =
                            handle_mcp(State(state), axum::http::HeaderMap::new(), Json(body))
                                .await;
                        let status = reply.status();
                        let bytes = axum::body::to_bytes(reply.into_body(), usize::MAX)
                            .await
                            .unwrap();
                        (status, bytes)
                    }
                };
                let shown = |bytes: &[u8]| -> Vec<String> {
                    let response: serde_json::Value = serde_json::from_slice(bytes).unwrap();
                    let text = response["result"]["content"][0]["text"]
                        .as_str()
                        .unwrap_or_else(|| panic!("reply: {response}"));
                    let reply: serde_json::Value = serde_json::from_str(text).unwrap();
                    reply["golden_rules"]
                        .as_array()
                        .unwrap_or_else(|| panic!("golden_rules: {reply}"))
                        .iter()
                        .map(|r| r["id"].as_str().unwrap().to_string())
                        .collect()
                };
                let both = vec!["gr-1".to_string(), "g-1".to_string()];

                let (status, bytes) = post(None, serde_json::json!({"request_id": "n1"})).await;
                assert_eq!(status, axum::http::StatusCode::ACCEPTED);
                assert!(bytes.is_empty(), "a notification is not answered");
                let (status, bytes) = post(
                    Some(serde_json::json!(1)),
                    serde_json::json!({"request_id": "r1"}),
                )
                .await;
                assert_eq!(status, axum::http::StatusCode::OK);
                assert_eq!(shown(&bytes), both, "the notification recorded nothing");

                let give_back = serde_json::json!({"request_id": "n2", "forget_request": ["r1"]});
                let (status, _) = post(None, give_back).await;
                assert_eq!(status, axum::http::StatusCode::ACCEPTED);
                let (_, bytes) = post(
                    Some(serde_json::json!(2)),
                    serde_json::json!({"request_id": "r2"}),
                )
                .await;
                assert!(shown(&bytes).is_empty(), "the give-back was not applied");
            });
    }

    /// A lifecycle report through the `neurostrata_session_report` call empties the very ledger
    /// the /mcp file touch reads, for the session and its subagents, and
    /// leaves another session alone; a case variant of the stored namespace
    /// reaches the same scope.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // current-thread runtime; no task here re-takes it
    async fn a_session_event_resets_the_ledger_file_touch_reads() {
        use crate::context::delivered::{EpochStart, SessionScope};
        let root = scratch_root("session-event-ledger");
        std::fs::create_dir_all(&root).unwrap();
        // A folder the namespace does not own: its marker names another one,
        // so the folder check refuses reports from it.
        let foreign_root = scratch_root("session-event-ledger-foreign");
        std::fs::create_dir_all(&foreign_root).unwrap();
        crate::root_marker::write_new_marker(
            &foreign_root,
            &crate::root_marker::RootConfig::new("other-ns"),
        )
        .unwrap();
        let state = caller_path_state(&root, vec![]).await;
        // As file_touch_plan builds it for memories stored under "NS", in a
        // request without a principal header.
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // Windows keeps the temp folder inside the home folder, and a folder
        // there without a project marker is refused.
        let _home = crate::rebac::tests::HomeGuard::empty();
        let caller = request_authenticated_principal(&axum::http::HeaderMap::new());
        let scope = |session: &str, agent: Option<&str>| {
            crate::server::as_principal(&caller, || SessionScope::new("NS", session, agent))
        };
        let key = vec!["m1#abc".to_string()];
        for s in [
            scope("s1", None),
            scope("s1", Some("a1")),
            scope("s2", None),
        ] {
            state.delivered.begin_epoch(&s, EpochStart::Resume);
            state.delivered.mark_delivered(&s, &key);
        }
        let body = serde_json::json!({
            "namespace": "ns", "session_id": "s1", "folder": root.to_string_lossy(),
            "kind": "start", "reason": "clear"
        });
        let reply =
            reply_json(&mcp_rpc(&state, axum::http::HeaderMap::new(), report_request(body)).await);
        assert_eq!(reply["ok"], true, "the clear: {reply}");
        assert!(!state.delivered.is_delivered(&scope("s1", None), "m1#abc"));
        assert!(!state
            .delivered
            .is_delivered(&scope("s1", Some("a1")), "m1#abc"));
        assert!(state.delivered.is_delivered(&scope("s2", None), "m1#abc"));
        // A recall-only report from a folder the namespace does not own
        // resets nothing: the delivered key is neither dropped from the
        // ledger nor re-sent (F0374).
        state.delivered.mark_delivered(&scope("s2", None), &key);
        let foreign = serde_json::json!({
            "namespace": "ns", "session_id": "s2", "folder": foreign_root.to_string_lossy(),
            "kind": "compact", "recall_only": true
        });
        let reply = reply_json(
            &mcp_rpc(
                &state,
                axum::http::HeaderMap::new(),
                report_request(foreign),
            )
            .await,
        );
        assert_eq!(
            reply["skipped"],
            serde_json::json!("folder not authorized"),
            "{reply}"
        );
        assert!(
            state.delivered.is_delivered(&scope("s2", None), "m1#abc"),
            "a foreign folder's recall-only report must not drop the key"
        );
        // The same report from an owned folder resets the epoch once and
        // applies nothing else.
        let ours = serde_json::json!({
            "namespace": "ns", "session_id": "s2", "folder": root.to_string_lossy(),
            "kind": "compact", "recall_only": true
        });
        let reply =
            reply_json(&mcp_rpc(&state, axum::http::HeaderMap::new(), report_request(ours)).await);
        assert_eq!(reply["ok"], serde_json::json!(true), "{reply}");
        assert!(!state.delivered.is_delivered(&scope("s2", None), "m1#abc"));
        // A touch that records after the reset suppresses the next one: the
        // reset did not leave the scope unable to record (no repeated
        // re-send).
        state.delivered.mark_delivered(&scope("s2", None), &key);
        assert!(state.delivered.is_delivered(&scope("s2", None), "m1#abc"));
    }

    /// One JSON-RPC request through `handle_mcp` as the authenticated admin
    /// transport (the daemon's base principal is `admin`): the parsed reply.
    async fn mcp_rpc(
        state: &AppState,
        headers: axum::http::HeaderMap,
        request: serde_json::Value,
    ) -> serde_json::Value {
        let reply = with_authenticated_admin_transport(handle_mcp(
            State(state.clone()),
            headers,
            Json(request),
        ))
        .await;
        let body = axum::body::to_bytes(reply.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&body).unwrap()
    }

    /// The `tools/call` request for a session report.
    fn report_request(report: serde_json::Value) -> serde_json::Value {
        serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {
                "name": crate::server::SESSION_REPORT_TOOL,
                "arguments": {"report": report}
            }
        })
    }

    /// The first text block of a tool reply, parsed as JSON.
    fn reply_json(reply: &serde_json::Value) -> serde_json::Value {
        let text = reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("a tool reply: {reply}"));
        serde_json::from_str(text).unwrap_or_else(|e| panic!("JSON text ({e}): {text}"))
    }

    /// One client's two routes into the ledger, over a real store with one
    /// rule on `src/a.rs`, in a daemon whose base principal is `admin`, which
    /// accepts the principal the header names. `who: None` sends no header.
    struct LedgerRoutes {
        state: AppState,
        /// The namespace's project root: reports must come from it to be
        /// applied at all (F0374).
        root: std::path::PathBuf,
        // Declared before `_base` so it drops while `_base` still holds the
        // env lock.
        _home: crate::rebac::tests::HomeGuard,
        _base: crate::test_support::BasePrincipal,
    }

    impl LedgerRoutes {
        async fn new(tag: &str) -> Self {
            let base = crate::test_support::base_principal("admin");
            // Windows keeps the temp folder inside the home folder, and a
            // folder there without a project marker is refused.
            let home = crate::rebac::tests::HomeGuard::empty();
            let root = scratch_root(tag);
            std::fs::create_dir_all(&root).unwrap();
            let store: Arc<dyn crate::traits::VectorStore> = Arc::new(
                crate::store::LadybugStore::for_testing(root.join("db"), 8)
                    .expect("open the store"),
            );
            store.init("ns").await.expect("init the namespace");
            let rule = crate::traits::MemoryPayload {
                content: "rule a".to_string(),
                user_id: "test".to_string(),
                memory_type: "rule".to_string(),
                agent_name: None,
                location: String::new(),
                location_lines: String::new(),
                metadata: serde_json::json!({"governs": ["src/a.rs"]}),
            };
            store
                .upsert("ns", "rule:a", vec![0.1; 8], rule)
                .await
                .expect("seed the rule");
            let state = state_with_store(&root, vec![], store).await;
            Self {
                state,
                root,
                _home: home,
                _base: base,
            }
        }

        fn headers(who: Option<&'static str>) -> axum::http::HeaderMap {
            let mut headers = axum::http::HeaderMap::new();
            if let Some(who) = who {
                headers.insert(
                    "x-neurostrata-principal",
                    axum::http::HeaderValue::from_static(who),
                );
            }
            headers
        }

        /// A report the call skipped leaves the ledger as it was, which
        /// some checks cannot tell from a resume; a skip still answers with
        /// a reply, so its body is checked.
        fn assert_applied(reply: &serde_json::Value, what: &str) {
            let body = reply_json(reply);
            assert_eq!(body["ok"], true, "{what}: {body}");
            assert!(body["skipped"].is_null(), "{what}: {body}");
        }

        /// A start of session `s1` for `reason`, over POST /mcp.
        async fn report(&self, who: Option<&'static str>, reason: &str) {
            let event = serde_json::json!({
                "namespace": "ns", "session_id": "s1", "folder": self.root.to_string_lossy(),
                "kind": "start", "reason": reason, "recall_only": true
            });
            let reply = mcp_rpc(&self.state, Self::headers(who), report_request(event)).await;
            Self::assert_applied(&reply, &format!("report {reason}"));
        }

        /// An end of session `s1`, over POST /mcp.
        async fn end(&self, who: Option<&'static str>) {
            let event = serde_json::json!({
                "namespace": "ns", "session_id": "s1", "folder": self.root.to_string_lossy(),
                "kind": "end", "recall_only": true
            });
            let reply = mcp_rpc(&self.state, Self::headers(who), report_request(event)).await;
            Self::assert_applied(&reply, "end");
        }

        /// The ids one file touch of session `s1` sends, over POST /mcp.
        async fn touch(&self, who: Option<&'static str>) -> Vec<String> {
            let call = serde_json::json!({
                "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {
                    "name": "neurostrata_context_plan", "arguments": {
                        "namespace": "ns", "trigger": "file_touch",
                        "files": ["src/a.rs"], "session_id": "s1"
                    }
                }
            });
            let reply = with_authenticated_admin_transport(handle_mcp(
                State(self.state.clone()),
                Self::headers(who),
                Json(call),
            ))
            .await;
            let body = axum::body::to_bytes(reply.into_body(), usize::MAX)
                .await
                .unwrap();
            let reply: serde_json::Value = serde_json::from_slice(&body).unwrap();
            let text = reply["result"]["content"][0]["text"]
                .as_str()
                .unwrap_or_else(|| panic!("a tool reply: {reply}"));
            let plan: serde_json::Value = serde_json::from_str(text).unwrap();
            plan["files"][0]["memories"]
                .as_array()
                .unwrap_or_else(|| panic!("the file's memories: {plan}"))
                .iter()
                .map(|m| m["id"].as_str().unwrap().to_string())
                .collect()
        }
    }

    /// One principal's calls and reports share what a session received, and
    /// another named principal's calls with the same session id neither use
    /// it nor change it.
    #[tokio::test]
    async fn a_session_id_is_shared_by_both_routes_of_one_principal_only() {
        let routes = LedgerRoutes::new("ledger-per-principal").await;
        let (alice, bob) = (Some("alice"), Some("bob"));
        routes.report(alice, "startup").await;
        assert_eq!(routes.touch(alice).await, ["rule:a"], "first touch");
        assert!(routes.touch(alice).await.is_empty(), "alice has it");
        assert_eq!(routes.touch(bob).await, ["rule:a"], "bob never got it");
        assert!(routes.touch(bob).await.is_empty(), "bob has it");

        routes.report(bob, "clear").await;
        assert!(routes.touch(alice).await.is_empty(), "alice did not clear");
        assert_eq!(routes.touch(bob).await, ["rule:a"], "bob's clear was used");

        routes.report(alice, "clear").await;
        assert_eq!(
            routes.touch(alice).await,
            ["rule:a"],
            "alice's clear was used"
        );
    }

    /// A client that sends the principal header on only one of its two
    /// routes still gets its memories again after a clear; a resume keeps
    /// them.
    #[tokio::test]
    async fn a_clear_reaches_file_touch_when_only_one_route_names_a_principal() {
        let alice = Some("alice");
        for (tag, calls, reports) in [
            ("ledger-header-on-calls", alice, None),
            ("ledger-header-on-reports", None, alice),
        ] {
            let routes = LedgerRoutes::new(tag).await;
            routes.report(reports, "startup").await;
            assert_eq!(routes.touch(calls).await, ["rule:a"], "{tag}: first touch");
            routes.report(reports, "resume").await;
            assert!(routes.touch(calls).await.is_empty(), "{tag}: a resume");
            routes.report(reports, "clear").await;
            assert_eq!(routes.touch(calls).await, ["rule:a"], "{tag}: a clear");
        }
    }

    /// Ending through either route stops suppression on the other. Resume
    /// revives only its reporting route, so a mixed-header client safely gets
    /// the memories again until it reports Resume on the other route too.
    #[tokio::test]
    async fn a_resume_revives_only_its_reporting_route_after_an_end() {
        let alice = Some("alice");
        for (tag, calls, reports) in [
            ("ledger-end-header-on-calls", alice, None),
            ("ledger-end-header-on-reports", None, alice),
            ("ledger-resume-same-route", alice, alice),
        ] {
            let routes = LedgerRoutes::new(tag).await;
            routes.report(reports, "startup").await;
            assert_eq!(routes.touch(calls).await, ["rule:a"], "{tag}: first touch");
            routes.end(reports).await;
            assert_eq!(routes.touch(calls).await, ["rule:a"], "{tag}: after end");
            routes.report(reports, "resume").await;
            if calls == reports {
                assert!(routes.touch(calls).await.is_empty(), "{tag}: resumed set");
            } else {
                assert_eq!(
                    routes.touch(calls).await,
                    ["rule:a"],
                    "{tag}: the unreported route stayed ended"
                );
                routes.report(calls, "resume").await;
                assert!(
                    routes.touch(calls).await.is_empty(),
                    "{tag}: both routes resumed"
                );
            }
        }

        let routes = LedgerRoutes::new("ledger-end-named-isolation").await;
        let bob = Some("bob");
        routes.report(alice, "startup").await;
        routes.report(bob, "startup").await;
        assert_eq!(routes.touch(alice).await, ["rule:a"], "alice's first touch");
        assert_eq!(routes.touch(bob).await, ["rule:a"], "bob's first touch");
        assert!(routes.touch(alice).await.is_empty(), "alice has it");
        assert!(routes.touch(bob).await.is_empty(), "bob has it");
        routes.end(alice).await;
        assert_eq!(routes.touch(alice).await, ["rule:a"], "alice ended");
        assert!(routes.touch(bob).await.is_empty(), "bob stays live");
    }

    /// A store with namespace `ns` whose root is a scratch folder and one
    /// task `t-1` held by session `ses-a`, behind a daemon whose base
    /// principal is `admin`: the setup for session reports over POST /mcp.
    struct ReportRig {
        state: AppState,
        store: Arc<dyn crate::traits::VectorStore>,
        root: std::path::PathBuf,
        _base: crate::test_support::BasePrincipal,
    }

    impl ReportRig {
        async fn new(tag: &str) -> Self {
            let root = scratch_root(tag);
            std::fs::create_dir_all(&root).unwrap();
            let root_s = root.to_string_lossy().into_owned();
            let store: Arc<dyn crate::traits::VectorStore> = Arc::new(
                crate::store::LadybugStore::for_testing(root.join("db"), 8)
                    .expect("open the store"),
            );
            store.init("global").await.unwrap();
            store.init("ns").await.unwrap();
            let emb: Arc<dyn crate::traits::Embedder> = Arc::new(StubEmbedder { dimensions: 8 });
            crate::registry::cache_project_root(&store, Some(&emb), "ns", &root_s).await;
            let at = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
            let mut task = serde_json::Map::new();
            task.insert("status".into(), serde_json::json!("in_progress"));
            task.insert("updated_at".into(), serde_json::json!(at));
            let claim = crate::task::claim::Claim {
                holder: crate::task::claim::Holder {
                    session_id: "ses-a".into(),
                    agent_id: None,
                },
                worktree: Some(root_s),
                branch: None,
                claimed_at: Some(at.clone()),
                last_claimed_at: None,
                earlier_claims: vec![],
                seen_at: Some(at),
                ended: None,
                revived_at: None,
                end_event_ids: vec![],
                history: vec![],
                legacy: false,
                corrupt_downgraded: false,
            };
            crate::task::claim::write_claim(&mut task, &claim, Some("agent"));
            store
                .upsert(
                    "ns",
                    "t-1",
                    emb.embed("t-1").await.unwrap(),
                    crate::traits::MemoryPayload {
                        content: "title of t-1".into(),
                        user_id: "tester".into(),
                        memory_type: "task".into(),
                        agent_name: None,
                        location: String::new(),
                        location_lines: String::new(),
                        metadata: serde_json::json!({ "task": serde_json::Value::Object(task) }),
                    },
                )
                .await
                .unwrap();
            let state = state_with_store(&root, vec![], store.clone()).await;
            Self {
                state,
                store,
                root,
                _base: crate::test_support::base_principal("admin"),
            }
        }

        /// A report of `kind` for `ses-a` from the project folder.
        fn report(&self, kind: &str) -> serde_json::Value {
            serde_json::json!({
                "namespace": "ns", "session_id": "ses-a",
                "folder": self.root.to_string_lossy(), "kind": kind, "reason": "manual"
            })
        }

        fn scope(&self) -> crate::context::delivered::SessionScope {
            crate::server::as_principal("admin", || {
                crate::context::delivered::SessionScope::new("ns", "ses-a", None)
            })
        }

        fn deliver(&self) {
            self.state
                .delivered
                .begin_epoch(&self.scope(), crate::context::delivered::EpochStart::Resume);
            self.state
                .delivered
                .mark_delivered(&self.scope(), &["m1#abc".to_string()]);
        }

        fn delivered(&self) -> bool {
            self.state.delivered.is_delivered(&self.scope(), "m1#abc")
        }

        /// One `tools/call` over POST /mcp; the JSON-RPC reply.
        async fn call(&self, name: &str, arguments: serde_json::Value) -> serde_json::Value {
            self.rpc(serde_json::json!({
                "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": {"name": name, "arguments": arguments}
            }))
            .await
        }

        async fn rpc(&self, request: serde_json::Value) -> serde_json::Value {
            let reply = with_authenticated_admin_transport(handle_mcp(
                State(self.state.clone()),
                axum::http::HeaderMap::new(),
                Json(request),
            ))
            .await;
            let body = axum::body::to_bytes(reply.into_body(), usize::MAX)
                .await
                .unwrap();
            serde_json::from_slice(&body).unwrap()
        }

        /// The first text block of a tool reply, parsed as JSON.
        fn json_text(reply: &serde_json::Value) -> serde_json::Value {
            let text = reply["result"]["content"][0]["text"]
                .as_str()
                .unwrap_or_else(|| panic!("a tool reply: {reply}"));
            serde_json::from_str(text).unwrap_or_else(|e| panic!("JSON text ({e}): {text}"))
        }
    }

    /// The report call is served by tools/call and absent from tools/list.
    #[tokio::test]
    async fn session_report_is_dispatched_but_not_listed() {
        let rig = ReportRig::new("report-unlisted").await;
        let listed = rig
            .rpc(serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}))
            .await;
        let names: Vec<&str> = listed["result"]["tools"]
            .as_array()
            .expect("tools")
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        assert!(!names.is_empty());
        assert!(
            !names.contains(&crate::server::SESSION_REPORT_TOOL),
            "{names:?}"
        );
        let reply = rig
            .call(
                crate::server::SESSION_REPORT_TOOL,
                serde_json::json!({"report": {}}),
            )
            .await;
        assert_eq!(
            ReportRig::json_text(&reply)["skipped"],
            serde_json::json!("missing namespace")
        );
    }

    /// A report that is missing or not an object is skipped, not an error,
    /// and leaves the delivery ledger alone.
    #[tokio::test]
    async fn session_report_malformed_report_shapes_are_lenient() {
        let rig = ReportRig::new("report-lenient").await;
        rig.deliver();
        let shapes = [
            serde_json::json!({}),
            serde_json::json!({"report": null}),
            serde_json::json!({"report": 1}),
            serde_json::json!({"report": "x"}),
            serde_json::json!({"report": []}),
        ];
        for arguments in shapes {
            let reply = rig
                .call(crate::server::SESSION_REPORT_TOOL, arguments.clone())
                .await;
            assert_eq!(
                ReportRig::json_text(&reply)["skipped"],
                serde_json::json!("missing namespace"),
                "{arguments}"
            );
            assert!(rig.delivered(), "{arguments}: the ledger changed");
        }
    }

    /// A compaction over POST /mcp stores the handoff, keeps the claim and
    /// clears the ledger the file touch reads.
    #[tokio::test]
    async fn session_report_accepted_compact_through_mcp() {
        let rig = ReportRig::new("report-compact").await;
        rig.deliver();
        let reply = rig
            .call(
                crate::server::SESSION_REPORT_TOOL,
                serde_json::json!({"report": rig.report("compact")}),
            )
            .await;
        assert_eq!(ReportRig::json_text(&reply)["ok"], serde_json::json!(true));
        let (_, payload) = rig.store.get("ns", "t-1").await.unwrap().unwrap();
        let task = &payload.metadata["task"];
        let last = task["history"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|h| h["note"].as_str())
            .next_back()
            .expect("a handoff note");
        assert!(last.starts_with("handoff (manual, "), "{last}");
        assert!(crate::task::claim::read_claim(task)
            .unwrap()
            .ended
            .is_none());
        assert!(!rig.delivered());
    }

    /// Queues one mesh notice for `session` in `ns` on the process-wide
    /// attention filter, which a call naming either one would drain.
    fn queue_mesh_notice(ns: &str, session: &str) {
        use crate::synaptic_mesh::attention::{global_attention_filter, SessionWorkingSet};
        use crate::synaptic_mesh::frame::{MeshFrame, MeshPayloadKind};
        let filter = global_attention_filter();
        filter.register_or_update_session(SessionWorkingSet {
            session_id: session.into(),
            namespace: ns.into(),
            twin_ids: std::collections::BTreeSet::from(["report-attn-twin".to_string()]),
            ..Default::default()
        });
        let frame = MeshFrame {
            mesh_id: "m1".into(),
            epoch: 1,
            origin_node_id: "did:key:z6Mkp99998f2a".into(),
            seq: 1,
            lamport_ts: 1,
            timestamp_ms: 1000,
            namespace: ns.into(),
            visible_to: vec![],
            kind: MeshPayloadKind::TwinDelta {
                twin_id: "report-attn-twin".into(),
                version: 2,
                source: "sensor".into(),
                rdf_patch: String::new(),
                changed_variables: std::collections::BTreeMap::from([("p".to_string(), 1.0)]),
            },
            signature: "sig".into(),
        };
        assert_eq!(filter.evaluate_inbound_frame(&frame).len(), 1);
    }

    /// The next ordinary call for `session` in `ns` carries the notice.
    async fn assert_notice_pending(rig: &ReportRig, ns: &str, session: &str) {
        let next = rig
            .call(
                "neurostrata_list_namespaces",
                serde_json::json!({"namespace": ns, "session_id": session}),
            )
            .await;
        let text = next["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("NeuroMesh"), "{next}");
    }

    /// A report call neither records its top-level arguments in the working
    /// set nor takes the mesh notice waiting for them, whether the report is
    /// accepted or refused; the next ordinary call takes the notice.
    #[tokio::test]
    async fn session_report_skips_attention_and_notices() {
        let rig = ReportRig::new("report-attention").await;
        let (ns, session) = ("report-attn-ns", "report-attn-session");
        let file = format!("src/report-attn-{}.rs", uuid::Uuid::new_v4());
        queue_mesh_notice(ns, session);
        let refused = serde_json::json!({"namespace": "ns", "session_id": "ses-a",
            "folder": "/not/the/project/folder", "kind": "compact"});
        for (report, accepted) in [(rig.report("compact"), true), (refused, false)] {
            let reply = rig
                .call(
                    crate::server::SESSION_REPORT_TOOL,
                    serde_json::json!({
                        "namespace": ns, "session_id": session,
                        "file_path": file, "report": report
                    }),
                )
                .await;
            let body = ReportRig::json_text(&reply);
            if accepted {
                assert_eq!(body["ok"], serde_json::json!(true), "{body}");
            } else {
                assert_eq!(
                    body["skipped"],
                    serde_json::json!("folder not authorized"),
                    "{body}"
                );
            }
            assert_eq!(reply["result"]["content"].as_array().unwrap().len(), 1);
            let seen = crate::synaptic_mesh::attention::global_attention_filter()
                .working_set(session)
                .expect("registered");
            assert!(!seen.file_targets.contains(&file), "{seen:?}");
        }
        assert_notice_pending(&rig, ns, session).await;
    }

    /// An older daemon answers the report name as an unknown tool: a nested
    /// report there is read by nothing, and the call takes no notice and
    /// records no file (the arguments name none at the top level it reads).
    #[tokio::test]
    async fn unknown_tool_with_nested_report_takes_no_notice() {
        let rig = ReportRig::new("report-unknown").await;
        let (ns, session) = ("report-unk-ns", "report-unk-session");
        queue_mesh_notice(ns, session);
        let file = format!("src/report-unk-{}.rs", uuid::Uuid::new_v4());
        let name = format!("{}_x", crate::server::SESSION_REPORT_TOOL);
        let reply = rig
            .call(
                &name,
                serde_json::json!({"report": {
                    "namespace": ns, "session_id": session, "file_path": file,
                    "folder": rig.root.to_string_lossy(), "kind": "end"
                }}),
            )
            .await;
        let text = reply["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.starts_with("Unknown tool"), "{text}");
        assert_eq!(reply["result"]["content"].as_array().unwrap().len(), 1);
        let seen = crate::synaptic_mesh::attention::global_attention_filter()
            .working_set(session)
            .expect("registered");
        assert!(!seen.file_targets.contains(&file), "{seen:?}");
        assert_notice_pending(&rig, ns, session).await;
    }

    /// An end over POST /mcp ends the claim and answers with the report's
    /// result: ok, what it did, nothing skipped and no handoffs.
    #[tokio::test]
    async fn session_report_accepted_end_through_mcp() {
        let rig = ReportRig::new("report-end-mcp").await;
        let reply = rig
            .call(
                crate::server::SESSION_REPORT_TOOL,
                serde_json::json!({"report": rig.report("end")}),
            )
            .await;
        let body = ReportRig::json_text(&reply);
        assert_eq!(body["ok"], serde_json::json!(true), "{body}");
        let (_, payload) = rig.store.get("ns", "t-1").await.unwrap().unwrap();
        let held = crate::task::claim::read_claim(&payload.metadata["task"]).unwrap();
        assert!(held.ended.is_some());
        assert!(
            !body["did"].as_array().expect("did array").is_empty(),
            "{body}"
        );
        assert!(body["skipped"].is_null(), "{body}");
        assert!(body.get("handoffs").is_none(), "{body}");
    }

    /// A replacing start over POST /mcp moves the ended session's claim,
    /// shows the handoff the old session left, and clears the new set.
    #[tokio::test]
    async fn session_report_replacement_start_through_mcp() {
        let rig = ReportRig::new("report-start-mcp").await;
        let send = |report: serde_json::Value| {
            rig.call(
                crate::server::SESSION_REPORT_TOOL,
                serde_json::json!({ "report": report }),
            )
        };
        let compact = ReportRig::json_text(&send(rig.report("compact")).await);
        assert_eq!(compact["ok"], serde_json::json!(true), "{compact}");
        let end = ReportRig::json_text(&send(rig.report("end")).await);
        assert_eq!(end["ok"], serde_json::json!(true), "{end}");
        let new_scope = crate::server::as_principal("admin", || {
            crate::context::delivered::SessionScope::new("ns", "ses-c", None)
        });
        rig.state
            .delivered
            .begin_epoch(&new_scope, crate::context::delivered::EpochStart::Resume);
        rig.state
            .delivered
            .mark_delivered(&new_scope, &["m1#abc".to_string()]);
        let mut start = rig.report("start");
        start["session_id"] = serde_json::json!("ses-c");
        start["replaces"] = serde_json::json!("ses-a");
        start["reason"] = serde_json::json!("clear");
        let body = ReportRig::json_text(&send(start).await);
        assert_eq!(body["ok"], serde_json::json!(true), "{body}");
        let (_, payload) = rig.store.get("ns", "t-1").await.unwrap().unwrap();
        let held = crate::task::claim::read_claim(&payload.metadata["task"]).unwrap();
        assert_eq!(held.holder.session_id, "ses-c");
        // An admin start may sign for the claim: its entry reaches the MCP
        // reply as `handed_over` with no `signed` key.
        let moved = body["did"]
            .as_array()
            .expect("did array")
            .iter()
            .find(|e| e["task_id"] == "t-1" && e["action"] == "handed_over")
            .unwrap_or_else(|| panic!("a handed_over entry for t-1: {body}"));
        assert!(moved.get("signed").is_none(), "{body}");
        let handoffs = body["handoffs"].as_array().expect("handoffs array");
        assert!(!handoffs.is_empty(), "{body}");
        assert!(handoffs.iter().all(serde_json::Value::is_object), "{body}");
        assert!(!rig.state.delivered.is_delivered(&new_scope, "m1#abc"));
    }

    /// A compaction whose write fails answers with an error (the plugin
    /// retries) yet clears the ledger; a retry that lands clears it again.
    #[tokio::test]
    async fn session_report_partial_compact_through_mcp() {
        use std::sync::atomic::Ordering;
        let mut rig = ReportRig::new("report-partial-mcp").await;
        let flaky = Arc::new(crate::task::session_events::tests::FlakyStore::over(
            rig.store.clone(),
        ));
        flaky.fail_writes.store(true, Ordering::SeqCst);
        rig.state = state_with_store(&rig.root, vec![], flaky.clone()).await;
        rig.deliver();
        let reply = rig
            .call(
                crate::server::SESSION_REPORT_TOOL,
                serde_json::json!({"report": rig.report("compact")}),
            )
            .await;
        let body = ReportRig::json_text(&reply);
        assert!(body["error"].is_string(), "{body}");
        assert!(!rig.delivered(), "cleared on a partial");
        flaky.fail_writes.store(false, Ordering::SeqCst);
        rig.deliver();
        let reply = rig
            .call(
                crate::server::SESSION_REPORT_TOOL,
                serde_json::json!({"report": rig.report("compact")}),
            )
            .await;
        let body = ReportRig::json_text(&reply);
        assert!(body["error"].is_null(), "{body}");
        assert!(!rig.delivered(), "cleared on the retry");
    }

    /// Session reports travel on POST /mcp only: the old route is gone, even
    /// for a caller that is authenticated and sends a valid body.
    #[tokio::test]
    async fn session_event_route_is_gone() {
        use tower::ServiceExt;
        let rig = ReportRig::new("report-route-gone").await;
        let app = daemon_router(rig.state.clone());
        let response = app
            .oneshot(
                axum::http::Request::builder()
                    .method(axum::http::Method::POST)
                    .uri("/session/event")
                    .header(axum::http::header::HOST, "127.0.0.1")
                    .header(
                        axum::http::header::AUTHORIZATION,
                        "Bearer test-daemon-token",
                    )
                    .header(axum::http::header::CONTENT_TYPE, "application/json")
                    .body(axum::body::Body::from(rig.report("end").to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::NOT_FOUND);
    }

    /// #766 P2-2: the call derives the principal from the transport only.
    /// The body names a session that holds a live claim, but the caller is
    /// anonymous with no session-file evidence: if the handler read the
    /// body's `session_id` as the principal, the claim would be ended. It
    /// must be refused and the claim left live.
    #[tokio::test]
    async fn session_report_ignores_body_session_id_for_the_principal() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _principal = crate::rebac::tests::EnvGuard::set("NEUROSTRATA_PRINCIPAL", "anonymous");
        // Windows keeps the temp folder inside the home folder, and a folder
        // there without a project marker is refused.
        let _home = crate::rebac::tests::HomeGuard::empty();

        let root = scratch_root("session-event-body-principal");
        std::fs::create_dir_all(&root).unwrap();
        let root_s = root.to_string_lossy().into_owned();
        let db_dir = root.join("db");
        let store: Arc<dyn crate::traits::VectorStore> = Arc::new(
            crate::store::LadybugStore::for_testing(&db_dir, 8).expect("open LadybugStore"),
        );
        store.init("global").await.unwrap();
        store.init("NS").await.unwrap();
        let emb: Arc<dyn crate::traits::Embedder> = Arc::new(StubEmbedder { dimensions: 8 });
        crate::registry::cache_project_root(&store, Some(&emb), "NS", &root_s).await;

        // One in-progress task held by the session the body will name.
        let at = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
        let mut task = serde_json::Map::new();
        task.insert("status".into(), serde_json::json!("in_progress"));
        task.insert("updated_at".into(), serde_json::json!(at));
        let claim = crate::task::claim::Claim {
            holder: crate::task::claim::Holder {
                session_id: "ses-victim".into(),
                agent_id: None,
            },
            worktree: Some(root_s.clone()),
            branch: None,
            claimed_at: Some(at.clone()),
            last_claimed_at: None,
            earlier_claims: vec![],
            seen_at: Some(at.clone()),
            ended: None,
            revived_at: None,
            end_event_ids: vec![],
            history: vec![],
            legacy: false,
            corrupt_downgraded: false,
        };
        crate::task::claim::write_claim(&mut task, &claim, Some("agent"));
        let vector = emb.embed("t-victim").await.unwrap();
        store
            .upsert(
                "NS",
                "t-victim",
                vector,
                crate::traits::MemoryPayload {
                    content: "title of t-victim".into(),
                    user_id: "tester".into(),
                    memory_type: "task".into(),
                    agent_name: None,
                    location: String::new(),
                    location_lines: String::new(),
                    metadata: serde_json::json!({ "task": serde_json::Value::Object(task) }),
                },
            )
            .await
            .unwrap();

        let state = state_with_store(&root, vec![], store.clone()).await;
        let body = serde_json::json!({
            "namespace": "NS", "session_id": "ses-victim", "folder": root_s, "kind": "end"
        });
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            "x-neurostrata-principal",
            axum::http::HeaderValue::from_static("ses-victim"),
        );
        // No admin transport is installed, so the header names no principal.
        let reply = handle_mcp(State(state), headers, Json(report_request(body))).await;
        let bytes = axum::body::to_bytes(reply.into_body(), usize::MAX)
            .await
            .unwrap();
        let reply = reply_json(&serde_json::from_slice(&bytes).unwrap());
        // The identity gate, not the evidence gate, is what refuses here: the
        // caller is anonymous, so even a held claim named by the body cannot
        // be ended. A body-selected principal would pass this gate.
        assert_eq!(
            reply["skipped"],
            serde_json::json!("caller is not authorized for this session event"),
            "{reply}"
        );
        let (_, payload) = store
            .get("NS", "t-victim")
            .await
            .unwrap()
            .expect("task row");
        let stored = crate::task::claim::read_claim(&payload.metadata["task"]).expect("claim");
        assert_eq!(stored.holder.session_id, "ses-victim");
        assert!(
            stored.ended.is_none(),
            "the body's session_id must not have selected the principal: {stored:?}"
        );
    }

    /// F0423: the authenticated admin transport capability is installed only
    /// by `auth_middleware` after bearer auth for an admin base. Admin
    /// delegation works through the real middleware; a non-admin base with the
    /// same header stays itself and cannot act as another principal.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // current-thread runtime; no task here re-takes it
    async fn auth_middleware_scopes_admin_transport_after_bearer_auth() {
        use tower::ServiceExt;

        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut principal = crate::rebac::tests::EnvGuard::set("NEUROSTRATA_PRINCIPAL", "admin");
        let _strict = crate::rebac::tests::EnvGuard::unset("NEUROSTRATA_STRICT_REBAC");
        let root = scratch_root("f0423-admin-transport");
        std::fs::create_dir_all(&root).unwrap();
        let state = caller_path_state(&root, vec![]).await;

        async fn who(headers: axum::http::HeaderMap) -> String {
            request_authenticated_principal(&headers)
        }

        let app = Router::new()
            .route("/who", get(who))
            .with_state(state.clone())
            .layer(axum::middleware::from_fn_with_state(state, auth_middleware));
        let request = |auth: bool, delegated: &'static str| {
            let mut builder = axum::http::Request::builder()
                .method(axum::http::Method::GET)
                .uri("/who")
                .header("x-neurostrata-principal", delegated);
            if auth {
                builder = builder.header(
                    axum::http::header::AUTHORIZATION,
                    "Bearer test-daemon-token",
                );
            }
            builder.body(axum::body::Body::empty()).unwrap()
        };

        let response = app.clone().oneshot(request(true, "eve")).await.unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        assert_eq!(response_body(response).await, "eve");
        let response = app.clone().oneshot(request(false, "eve")).await.unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::UNAUTHORIZED);

        principal.update("alice");
        let response = app.clone().oneshot(request(true, "eve")).await.unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        assert_eq!(
            response_body(response).await,
            "alice",
            "a non-admin request with the header cannot act as another principal"
        );
    }

    /// F-10 wiring pin: `auth_middleware` creates the memory guard for
    /// an authenticated non-/mcp route (a guard is in flight inside the
    /// handler), and for nothing else at this layer — /health returns
    /// before the guard site and /mcp is excluded from it. The handlers
    /// record procmem's in-flight count; assertions are relative to the
    /// count immediately before each request, the same baseline shape
    /// as procmem's own in-flight counting test.
    #[tokio::test]
    async fn auth_middleware_guards_only_authenticated_non_mcp_routes() {
        use tower::ServiceExt;

        let root = scratch_root("f10-middleware-wiring");
        std::fs::create_dir_all(&root).unwrap();
        let state = caller_path_state(&root, vec![]).await;
        let seen: Arc<Mutex<Vec<(&'static str, usize)>>> = Arc::new(Mutex::new(Vec::new()));
        let record = |name: &'static str, seen: Arc<Mutex<Vec<(&'static str, usize)>>>| {
            move || {
                let seen = seen.clone();
                async move {
                    seen.lock()
                        .unwrap()
                        .push((name, crate::procmem::in_flight_for_test()));
                    "ok"
                }
            }
        };
        let app = Router::new()
            .route("/health", get(record("health", seen.clone())))
            .route("/dummy", get(record("dummy", seen.clone())))
            .route("/mcp", post(record("mcp", seen.clone())))
            .with_state(state.clone())
            .layer(axum::middleware::from_fn_with_state(state, auth_middleware));

        let drive = |app: Router, uri: &'static str, method: axum::http::Method, auth: bool| async move {
            let mut builder = axum::http::Request::builder()
                .method(method)
                .uri(uri)
                .header(axum::http::header::HOST, "127.0.0.1");
            if auth {
                builder = builder.header(
                    axum::http::header::AUTHORIZATION,
                    "Bearer test-daemon-token",
                );
            }
            let before = crate::procmem::in_flight_for_test();
            let response = app
                .oneshot(builder.body(axum::body::Body::empty()).unwrap())
                .await
                .unwrap();
            (response.status(), before)
        };

        let (status, before) = drive(app.clone(), "/health", axum::http::Method::GET, false).await;
        assert_eq!(status, axum::http::StatusCode::OK);
        assert_eq!(
            seen.lock().unwrap().last().copied(),
            Some(("health", before)),
            "/health runs with no guard active"
        );

        let (status, before) = drive(app.clone(), "/dummy", axum::http::Method::GET, true).await;
        assert_eq!(status, axum::http::StatusCode::OK);
        assert_eq!(
            seen.lock().unwrap().last().copied(),
            Some(("dummy", before + 1)),
            "an authenticated route runs with the guard in flight"
        );

        let (status, before) = drive(app, "/mcp", axum::http::Method::POST, true).await;
        assert_eq!(status, axum::http::StatusCode::OK);
        assert_eq!(
            seen.lock().unwrap().last().copied(),
            Some(("mcp", before)),
            "/mcp runs with no guard at the middleware layer"
        );
    }

    /// Task 2 re-file (J6): an export target under an
    /// `allowed_external_dirs` entry is written — the escape hatch works
    /// at the handler, not only in the policy function.
    #[tokio::test]
    async fn export_graph_to_allowlisted_dir_succeeds() {
        let root = scratch_root("t2r-allow-export-root");
        std::fs::create_dir_all(&root).unwrap();
        let external = scratch_root("t2r-allow-export-external");
        std::fs::create_dir_all(&external).unwrap();
        let target = external.join("graph.json");
        let state = caller_path_state(&root, vec![external.clone()]).await;
        let out = handle_export_graph(
            State(state),
            Json(ExportGraphReq {
                target: target.display().to_string(),
                exclude_superseded: None,
                include_archived: None,
                anchor_root: None,
                source_id: None,
                clear: false,
            }),
        )
        .await
        .expect("an allowlisted export target is written");
        assert!(
            out.contains("Graph exported to"),
            "the handler's own answer: {out}"
        );
        assert!(
            target.exists(),
            "the export lands in the allowlisted dir: {}",
            target.display()
        );
        let written = std::fs::read_to_string(&target).unwrap();
        assert!(
            serde_json::from_str::<serde_json::Value>(&written).is_ok(),
            "the export is the graph JSON: {written}"
        );
    }

    /// Task 2 re-file (J6): an ingest tree under an
    /// `allowed_external_dirs` entry is walked — the shape the operator's
    /// beads/ingest flows outside a project root rely on.
    #[tokio::test]
    async fn ingest_under_allowlisted_dir_succeeds() {
        let root = scratch_root("t2r-allow-ingest-root");
        std::fs::create_dir_all(&root).unwrap();
        let external_tree = scratch_tree("t2r-allow-ingest-external");
        let state = caller_path_state(&root, vec![external_tree.clone()]).await;
        let out = handle_ingest(
            State(state),
            Json(IngestReq {
                dir: external_tree.display().to_string(),
                namespace: "t2r-ingest-allow".to_string(),
            }),
        )
        .await
        .expect("an allowlisted ingest tree is walked");
        assert!(
            out.0.get("state").is_some(),
            "the handler answers with the ingest progress: {}",
            out.0
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn daemon_action_route_matches_mcp_and_cli_parses_every_subcommand() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _credential_guard = credential_file_test_lock();
        let root = scratch_root("daemon-action-parity");
        std::fs::create_dir_all(&root).unwrap();
        let db_dir = root.join("db");
        let lb_store = Arc::new(
            crate::store::LadybugStore::for_testing(&db_dir, 8).expect("open LadybugStore"),
        );
        let mut root_env = crate::rebac::tests::EnvGuard::set(
            PROJECT_ROOT_ENV,
            root.to_str().expect("utf-8 scratch root"),
        );
        let probe = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = probe.local_addr().unwrap().to_string();
        drop(probe);
        let daemon = tokio::spawn(start_daemon_on(
            addr.clone(),
            Arc::new(StubEmbedder { dimensions: 8 }),
            lb_store,
            None,
        ));
        let base = format!("http://{addr}");
        let bare = reqwest::Client::new();
        wait_for_serving(&bare, &addr).await;
        root_env.clear();
        let token_dir = token_config_dir();
        let token = std::fs::read_to_string(token_dir.join("daemon.token")).unwrap();
        let operator = std::fs::read_to_string(token_dir.join("operator.token")).unwrap();
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            reqwest::header::AUTHORIZATION,
            reqwest::header::HeaderValue::from_str(&format!("Bearer {}", token.trim())).unwrap(),
        );
        headers.insert(
            "x-neurostrata-operator",
            reqwest::header::HeaderValue::from_str(operator.trim()).unwrap(),
        );
        let client = reqwest::Client::builder()
            .default_headers(headers)
            .build()
            .unwrap();

        let def_payload = serde_json::json!({
            "namespace": "daemon-act-ns",
            "action": "define",
            "definition": {
                "slug": "daemon-create-fact",
                "title": "Daemon Create Fact",
                "description": "Creates a governed fact via POST /action",
                "required_role": "editor",
                "parameters": {
                    "note": { "param_type": "string", "required": true }
                },
                "submission_criteria": [],
                "effects": [
                    {
                        "op": "upsert_memory",
                        "memory_type": "fact",
                        "content_template": "Daemon note: {{note}}",
                        "metadata_template": {}
                    }
                ]
            }
        });

        let def_res = client
            .post(format!("{base}/action"))
            .json(&def_payload)
            .send()
            .await
            .unwrap();
        assert_eq!(def_res.status(), axum::http::StatusCode::OK);
        let def_json: serde_json::Value = def_res.json().await.unwrap();
        assert_eq!(
            def_json["ok"],
            serde_json::json!(true),
            "daemon define: {def_json}"
        );
        assert_eq!(
            def_json["defined"]["slug"],
            serde_json::json!("daemon-create-fact")
        );

        let val_res = client
            .post(format!("{base}/action"))
            .json(&serde_json::json!({
                "namespace": "daemon-act-ns",
                "action": "validate",
                "slug": "daemon-create-fact",
                "params": { "note": "hello" }
            }))
            .send()
            .await
            .unwrap();
        let val_json: serde_json::Value = val_res.json().await.unwrap();
        assert_eq!(val_json["ok"], serde_json::json!(true));
        assert_eq!(val_json["valid"], serde_json::json!(true));

        let apply_res = client
            .post(format!("{base}/action"))
            .json(&serde_json::json!({
                "namespace": "daemon-act-ns",
                "action": "apply",
                "slug": "daemon-create-fact",
                "params": { "note": "hello" }
            }))
            .send()
            .await
            .unwrap();
        let apply_json: serde_json::Value = apply_res.json().await.unwrap();
        assert_eq!(
            apply_json["ok"],
            serde_json::json!(true),
            "daemon apply: {apply_json}"
        );
        let receipt_id = apply_json["applied"]["receipt_id"]
            .as_str()
            .expect("receipt_id")
            .to_string();

        let rev_res = client
            .post(format!("{base}/action"))
            .json(&serde_json::json!({
                "namespace": "daemon-act-ns",
                "action": "revert",
                "receipt_id": receipt_id
            }))
            .send()
            .await
            .unwrap();
        let rev_json: serde_json::Value = rev_res.json().await.unwrap();
        assert_eq!(
            rev_json["ok"],
            serde_json::json!(true),
            "daemon revert: {rev_json}"
        );

        let log_res = client
            .post(format!("{base}/action"))
            .json(&serde_json::json!({
                "namespace": "daemon-act-ns",
                "action": "log",
                "limit": 10
            }))
            .send()
            .await
            .unwrap();
        let log_json: serde_json::Value = log_res.json().await.unwrap();
        assert_eq!(log_json["ok"], serde_json::json!(true));
        assert_eq!(log_json["entries"].as_array().unwrap().len(), 2);

        stop_daemon(&client, &base, daemon).await;
    }

    /// Focused tests for Task 4: daemon watch composition and HTTP parity shims
    mod watch {
        use super::*;
        use axum::body::Body;
        use axum::http::{Method, Request, StatusCode};
        use axum::Router;
        use tower::ServiceExt;

        fn scratch_root(tag: &str) -> PathBuf {
            let dir = std::env::temp_dir().join(format!(
                "neurostrata-watch-test-{}-{}",
                std::process::id(),
                tag
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            dir
        }

        async fn make_test_app(root: &Path) -> (Router, AppState) {
            let state = caller_path_state(root, vec![]).await;
            let app = Router::new()
                .route("/ingest/watch/status", get(handle_ingest_watch_status))
                .route("/ingest/watch/unwatch", post(handle_ingest_watch_unwatch))
                .with_state(state.clone())
                .layer(axum::middleware::from_fn_with_state(
                    state.clone(),
                    auth_middleware,
                ));
            (app, state)
        }

        #[tokio::test]
        async fn watch_unwatch_shim_maps_valid_path() {
            let root = scratch_root("watch-unwatch-valid");
            std::fs::create_dir_all(&root).unwrap();
            let (app, state) = make_test_app(&root).await;
            // Registration belongs to the core port, not to an HTTP route.
            state
                .watch
                .register("test-ns", &root)
                .expect("core registration succeeds");
            let canonical = dunce::canonicalize(&root).unwrap();

            let req = serde_json::json!({
                "namespace": "test-ns",
                "dir_path": root.display().to_string()
            });
            let response = app
                .oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri("/ingest/watch/unwatch")
                        .header("Authorization", "Bearer test-daemon-token")
                        .header("Content-Type", "application/json")
                        .body(Body::from(req.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();

            assert_eq!(response.status(), StatusCode::OK);
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(json["removed"], true);
            assert_eq!(json["namespace"], "test-ns");
            assert_eq!(
                json["canonical_path"],
                canonical.to_string_lossy().to_string()
            );
            assert!(
                state.watch.status(Some("test-ns")).roots.is_empty(),
                "the core dropped the registration"
            );
        }

        #[tokio::test]
        async fn watch_unwatch_shim_refuses_j6_outside_path() {
            let root = scratch_root("watch-unwatch-outside");
            std::fs::create_dir_all(&root).unwrap();
            let (app, _state) = make_test_app(&root).await;

            // Try to unwatch a path outside the root: the J6 gate must refuse
            // before the core is reached.
            let outside = std::env::temp_dir().join("outside-watch-test");
            std::fs::create_dir_all(&outside).unwrap();
            let req = serde_json::json!({
                "namespace": "test-ns",
                "dir_path": outside.display().to_string()
            });
            let response = app
                .oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri("/ingest/watch/unwatch")
                        .header("Authorization", "Bearer test-daemon-token")
                        .header("Content-Type", "application/json")
                        .body(Body::from(req.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();

            // Should be 403 FORBIDDEN due to J6 path policy
            assert_eq!(response.status(), StatusCode::FORBIDDEN);
        }

        #[tokio::test]
        async fn watch_status_shim_serializes_all_fields_and_filters() {
            let root = scratch_root("watch-status");
            std::fs::create_dir_all(&root).unwrap();
            let (app, state) = make_test_app(&root).await;

            // Register two namespaces over the core port; the status shim
            // is the surface under test here.
            for ns in ["ns-a", "ns-b"] {
                state
                    .watch
                    .register(ns, &root)
                    .expect("core registration succeeds");
            }

            // Get status without filter (both namespaces)
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::GET)
                        .uri("/ingest/watch/status")
                        .header("Authorization", "Bearer test-daemon-token")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
            let roots = json["roots"].as_array().unwrap();
            assert_eq!(roots.len(), 2);
            // Check all fields present
            for root in roots {
                assert!(root["namespace"].is_string());
                assert!(root["canonical_path"].is_string());
                assert!(root["dirty"].is_boolean());
                assert!(root["pending_paths_count"].is_number());
                assert!(root["last_event_unix"].is_number() || root["last_event_unix"].is_null());
                assert!(
                    root["last_trigger_unix"].is_number() || root["last_trigger_unix"].is_null()
                );
                assert!(
                    root["last_ingest_state"].is_string() || root["last_ingest_state"].is_null()
                );
                assert!(
                    root["last_ingest_finished_unix"].is_number()
                        || root["last_ingest_finished_unix"].is_null()
                );
                assert!(root["backoff_attempt"].is_number());
                assert!(root["next_retry_unix"].is_number() || root["next_retry_unix"].is_null());
                assert!(root["watch_active"].is_boolean());
            }

            // Get status with namespace filter
            let response = app
                .oneshot(
                    Request::builder()
                        .method(Method::GET)
                        .uri("/ingest/watch/status?namespace=ns-a")
                        .header("Authorization", "Bearer test-daemon-token")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
            let roots = json["roots"].as_array().unwrap();
            assert_eq!(roots.len(), 1);
            assert_eq!(roots[0]["namespace"], "ns-a");
        }

        #[tokio::test]
        async fn watch_ingest_success_auto_registers() {
            let root = scratch_root("watch-auto-register");
            std::fs::write(root.join("lib.rs"), "pub fn probe() {}\n").unwrap();
            let (app, state) = make_test_app(&root).await;

            // Exercise the real handler so the auto-register hook call site
            // is covered, not just the core method it delegates to.
            let namespace = "auto-reg-ns";
            let out = handle_ingest(
                State(state),
                Json(IngestReq {
                    dir: root.display().to_string(),
                    namespace: namespace.to_string(),
                }),
            )
            .await
            .expect("ingest succeeds");
            assert!(
                out.0.get("state").is_some(),
                "the handler answered with ingest progress"
            );

            // Verify the root was registered by checking status
            let response = app
                .oneshot(
                    Request::builder()
                        .method(Method::GET)
                        .uri("/ingest/watch/status")
                        .header("Authorization", "Bearer test-daemon-token")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
            let roots = json["roots"].as_array().unwrap();
            assert_eq!(roots.len(), 1);
            assert_eq!(roots[0]["namespace"], namespace);
        }
    }

    // ---- HTTP namespace refusals (issue #412 / PR #451) --------------------
    //
    // The daemon's own REST handlers used to resolve the caller namespace (and
    // so list the catalog) before checking it. These tests drive the real
    // handlers over a Router with a counting MockStore: an invalid namespace
    // must answer 400 with the typed detail and leave every counter at zero.

    fn namespace_test_app(state: AppState) -> Router {
        Router::new()
            .route("/graph", get(handle_get_graph))
            .route("/ingest", post(handle_ingest))
            .route("/ingest-scip", post(handle_ingest_scip))
            .route("/delete", post(handle_delete))
            .route("/edit", post(handle_edit))
            .route("/set-metadata", post(handle_set_metadata))
            .route("/tasks/import", post(handle_tasks_import))
            .route("/tasks/gate", post(handle_tasks_gate))
            .route("/cli/read", post(handle_cli_read))
            .route("/cli/root", post(handle_cli_root))
            .route("/vault-sync", post(handle_http_vault_sync))
            .route("/data-connector", post(handle_http_data_connector))
            .route("/sparql", post(handle_http_sparql))
            .with_state(state)
    }

    fn json_post(uri: &str, body: &serde_json::Value) -> axum::http::Request<axum::body::Body> {
        axum::http::Request::builder()
            .method(axum::http::Method::POST)
            .uri(uri)
            .header(axum::http::header::CONTENT_TYPE, "application/json")
            .body(axum::body::Body::from(body.to_string()))
            .unwrap()
    }

    async fn response_body(response: axum::response::Response) -> String {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    #[test]
    fn namespace_refusal_is_a_typed_400() {
        let (status, detail) = super::namespace_refusal("bad/ns").unwrap_err();
        assert_eq!(status, axum::http::StatusCode::BAD_REQUEST);
        assert!(detail.starts_with("ERROR [NAMESPACE]"), "{detail}");
        for blank in ["", "   ", " probe "] {
            let (status, detail) = super::namespace_refusal(blank).unwrap_err();
            assert_eq!(status, axum::http::StatusCode::BAD_REQUEST, "{blank:?}");
            assert!(
                detail.starts_with("ERROR [NAMESPACE]"),
                "{blank:?}: {detail}"
            );
        }
        assert!(super::namespace_refusal("probe").is_ok());
    }

    #[tokio::test]
    async fn http_routes_refuse_invalid_namespaces_before_store_access() {
        use tower::ServiceExt;

        let root = scratch_root("http-ns-refusal");
        std::fs::create_dir_all(&root).unwrap();
        let mock = Arc::new(crate::guard::testkit::MockStore::new());
        let state = state_with_store(&root, vec![], mock.clone()).await;
        let app = namespace_test_app(state);

        // (raw value, its URL query spelling) for GET /graph.
        let invalid = [
            ("bad/ns", "bad%2Fns"),
            ("", ""),
            ("   ", "%20%20%20"),
            (" probe ", "%20probe%20"),
        ];

        for (raw, query) in invalid {
            let response = app
                .clone()
                .oneshot(
                    axum::http::Request::builder()
                        .method(axum::http::Method::GET)
                        .uri(format!("/graph?namespace={query}"))
                        .body(axum::body::Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                axum::http::StatusCode::BAD_REQUEST,
                "graph {raw:?}"
            );
            let body = response_body(response).await;
            assert!(
                body.starts_with("ERROR [NAMESPACE]"),
                "graph {raw:?}: {body}"
            );

            let cases = [
                (
                    "/ingest",
                    serde_json::json!({ "dir": root, "namespace": raw }),
                ),
                (
                    "/ingest-scip",
                    serde_json::json!({ "scip_path": root, "namespace": raw }),
                ),
                (
                    "/cli/read",
                    serde_json::json!({ "op": "list", "namespace": raw }),
                ),
                (
                    "/cli/read",
                    serde_json::json!({ "op": "project_root", "namespace": raw }),
                ),
                (
                    "/delete",
                    serde_json::json!({ "namespace": raw, "id": "m1" }),
                ),
                (
                    "/edit",
                    serde_json::json!({
                        "old_namespace": raw,
                        "id": "m1",
                        "new_namespace": "probe",
                        "content": "x",
                        "location": ""
                    }),
                ),
                (
                    "/edit",
                    serde_json::json!({
                        "old_namespace": "probe",
                        "id": "m1",
                        "new_namespace": raw,
                        "content": "x",
                        "location": ""
                    }),
                ),
                (
                    "/set-metadata",
                    serde_json::json!({ "namespace": raw, "id": "m1", "metadata": {} }),
                ),
                (
                    "/tasks/import",
                    serde_json::json!({ "namespace": raw, "from_beads": root }),
                ),
                ("/tasks/gate", serde_json::json!({ "namespace": raw })),
                (
                    "/cli/root",
                    serde_json::json!({ "op": "cache_root", "namespace": raw, "root": root }),
                ),
                (
                    "/vault-sync",
                    serde_json::json!({ "namespace": raw, "vault_path": root }),
                ),
            ];
            for (uri, payload) in cases {
                let response = app.clone().oneshot(json_post(uri, &payload)).await.unwrap();
                assert_eq!(
                    response.status(),
                    axum::http::StatusCode::BAD_REQUEST,
                    "{uri} {raw:?}"
                );
                let body = response_body(response).await;
                assert!(
                    body.starts_with("ERROR [NAMESPACE]"),
                    "{uri} {raw:?}: {body}"
                );
            }

            // The connector route wraps its typed refusal in the JSON shape
            // the rest of that surface uses; the status is still 400.
            let response = app
                .clone()
                .oneshot(json_post(
                    "/data-connector",
                    &serde_json::json!({
                        "namespace": raw,
                        "args": { "operation": "list_connectors" }
                    }),
                ))
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                axum::http::StatusCode::BAD_REQUEST,
                "data-connector {raw:?}"
            );
            let body = response_body(response).await;
            assert!(
                body.contains("ERROR [NAMESPACE]"),
                "data-connector {raw:?}: {body}"
            );

            // SPARQL shares the typed status; its body is the surface's JSON.
            let response = app
                .clone()
                .oneshot(json_post(
                    "/sparql",
                    &serde_json::json!({
                        "namespace": raw,
                        "query": "SELECT ?s WHERE { ?s ?p ?o }"
                    }),
                ))
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                axum::http::StatusCode::BAD_REQUEST,
                "sparql {raw:?}"
            );
            let body = response_body(response).await;
            assert!(body.contains("ERROR [NAMESPACE]"), "sparql {raw:?}: {body}");
        }

        assert_eq!(
            mock.list_namespaces_calls(),
            0,
            "no refused request may resolve a namespace (catalog read)"
        );
        assert_eq!(
            mock.list_calls(),
            0,
            "no refused request may scan a namespace"
        );
        assert_eq!(mock.get_calls(), 0, "no refused request may read a row");
        assert_eq!(mock.upsert_calls(), 0, "no refused request may write a row");
        assert_eq!(
            mock.delete_calls(),
            0,
            "no refused request may delete a row"
        );
    }

    /// F4: the daemon list reply pins its generation set end-to-end through
    /// the real route; a set that never settles is omitted rather than
    /// guessed, so doctor refuses it while a plain listing still gets rows.
    #[tokio::test]
    async fn cli_read_list_reports_rows_and_a_bracketed_generation_pin() {
        use tower::ServiceExt;

        let root = scratch_root("cli-read-list");
        std::fs::create_dir_all(&root).unwrap();
        let mock = Arc::new(crate::guard::testkit::MockStore::new());
        mock.set_active_generations(std::collections::HashSet::from([5]));
        let state = state_with_store(&root, vec![], mock).await;
        let app = namespace_test_app(state);

        let response = app
            .clone()
            .oneshot(json_post(
                "/cli/read",
                &serde_json::json!({ "op": "list", "namespace": "probe" }),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        let json: serde_json::Value = serde_json::from_str(&response_body(response).await).unwrap();
        assert_eq!(json["rows"], serde_json::json!([]));
        assert_eq!(json["active_generations"], serde_json::json!([5]));

        // A publication that flips the set on every bounded attempt leaves no
        // pin in the reply.
        let mock = Arc::new(crate::guard::testkit::MockStore::new());
        mock.set_active_generations_sequence(
            (1..=6)
                .map(|g| std::collections::HashSet::from([g]))
                .collect(),
        );
        let state = state_with_store(&root, vec![], mock).await;
        let app = namespace_test_app(state);
        let response = app
            .oneshot(json_post(
                "/cli/read",
                &serde_json::json!({ "op": "list", "namespace": "probe" }),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        let json: serde_json::Value = serde_json::from_str(&response_body(response).await).unwrap();
        assert_eq!(json["rows"], serde_json::json!([]));
        assert!(
            json.get("active_generations").is_none(),
            "an unsettled pin must be omitted, got {json}"
        );
    }

    #[tokio::test]
    async fn http_routes_refuse_malformed_and_foreign_ids_before_store_access() {
        use tower::ServiceExt;

        let root = scratch_root("http-id-refusal");
        std::fs::create_dir_all(&root).unwrap();

        // A malformed address is a syntax refusal: no catalog read and no
        // store call of any kind.
        for (uri, payload) in [
            (
                "/delete",
                serde_json::json!({ "namespace": "probe", "id": "bad id" }),
            ),
            (
                "/edit",
                serde_json::json!({
                    "old_namespace": "probe",
                    "id": "bad id",
                    "new_namespace": "probe",
                    "content": "x",
                    "location": ""
                }),
            ),
            (
                "/set-metadata",
                serde_json::json!({ "namespace": "probe", "id": "bad id", "metadata": {} }),
            ),
        ] {
            let mock = Arc::new(crate::guard::testkit::MockStore::new());
            let state = state_with_store(&root, vec![], mock.clone()).await;
            let app = namespace_test_app(state);
            let response = app.oneshot(json_post(uri, &payload)).await.unwrap();
            assert_eq!(
                response.status(),
                axum::http::StatusCode::BAD_REQUEST,
                "{uri}"
            );
            let body = response_body(response).await;
            assert!(body.starts_with("ERROR [ID]"), "{uri}: {body}");
            assert_eq!(mock.list_namespaces_calls(), 0, "{uri} catalog read");
            assert_eq!(mock.get_calls(), 0, "{uri} get");
            assert_eq!(mock.upsert_calls(), 0, "{uri} upsert");
            assert_eq!(mock.delete_calls(), 0, "{uri} delete");
        }

        // A well-formed but foreign-prefixed address is refused after the
        // namespace resolves and before any row is read, written or deleted.
        for (uri, payload) in [
            (
                "/delete",
                serde_json::json!({ "namespace": "probe", "id": "other::m1" }),
            ),
            (
                "/edit",
                serde_json::json!({
                    "old_namespace": "probe",
                    "id": "other::m1",
                    "new_namespace": "probe",
                    "content": "x",
                    "location": ""
                }),
            ),
            (
                "/set-metadata",
                serde_json::json!({ "namespace": "probe", "id": "other::m1", "metadata": {} }),
            ),
        ] {
            let mock = Arc::new(crate::guard::testkit::MockStore::new());
            let state = state_with_store(&root, vec![], mock.clone()).await;
            let app = namespace_test_app(state);
            let response = app.oneshot(json_post(uri, &payload)).await.unwrap();
            assert_eq!(
                response.status(),
                axum::http::StatusCode::BAD_REQUEST,
                "{uri}"
            );
            let body = response_body(response).await;
            assert!(body.starts_with("ERROR [ID]"), "{uri}: {body}");
            assert!(body.contains("names namespace"), "{uri}: {body}");
            assert_eq!(mock.get_calls(), 0, "{uri} get");
            assert_eq!(mock.upsert_calls(), 0, "{uri} upsert");
            assert_eq!(mock.delete_calls(), 0, "{uri} delete");
        }
    }

    #[tokio::test]
    async fn http_routes_refuse_a_non_string_namespace_before_store_access() {
        use tower::ServiceExt;

        let root = scratch_root("http-ns-shape-refusal");
        std::fs::create_dir_all(&root).unwrap();
        let shapes = [
            serde_json::json!(123),
            serde_json::json!({}),
            serde_json::json!([]),
            serde_json::Value::Null,
        ];
        for shape in shapes {
            for uri in ["/sparql", "/vault-sync", "/data-connector"] {
                let mock = Arc::new(crate::guard::testkit::MockStore::new());
                let state = state_with_store(&root, vec![], mock.clone()).await;
                let app = namespace_test_app(state);
                let payload = match uri {
                    "/sparql" => serde_json::json!({
                        "namespace": shape,
                        "query": "SELECT ?s WHERE { ?s ?p ?o }"
                    }),
                    "/vault-sync" => serde_json::json!({
                        "namespace": shape,
                        "vault_path": root
                    }),
                    _ => serde_json::json!({
                        "namespace": shape,
                        "args": { "operation": "list_connectors" }
                    }),
                };
                let response = app.oneshot(json_post(uri, &payload)).await.unwrap();
                assert_eq!(
                    response.status(),
                    axum::http::StatusCode::BAD_REQUEST,
                    "{uri} {shape}"
                );
                let body = response_body(response).await;
                assert!(body.contains("ERROR [NAMESPACE]"), "{uri} {shape}: {body}");
                assert_eq!(mock.list_namespaces_calls(), 0, "{uri} {shape}");
                assert_eq!(mock.get_calls(), 0, "{uri} {shape}");
                assert_eq!(mock.upsert_calls(), 0, "{uri} {shape}");
            }
        }
    }

    #[tokio::test]
    async fn http_get_graph_keeps_its_documented_global_default() {
        use tower::ServiceExt;

        let root = scratch_root("http-ns-global-default");
        std::fs::create_dir_all(&root).unwrap();
        let mock = Arc::new(crate::guard::testkit::MockStore::new());
        let state = state_with_store(&root, vec![], mock.clone()).await;
        let app = namespace_test_app(state);

        // No namespace argument still means "global", and that value passes
        // the shared check before the catalog is read.
        for uri in ["/graph", "/graph?namespace=global"] {
            let response = app
                .clone()
                .oneshot(
                    axum::http::Request::builder()
                        .method(axum::http::Method::GET)
                        .uri(uri)
                        .body(axum::body::Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), axum::http::StatusCode::OK, "{uri}");
        }
        assert_eq!(
            mock.list_namespaces_calls(),
            2,
            "each accepted graph read resolves the valid default"
        );
    }

    #[tokio::test]
    async fn http_get_graph_filters_to_global_plus_the_selected_namespace() {
        use tower::ServiceExt;

        let root = scratch_root("http-graph-filter");
        std::fs::create_dir_all(&root).unwrap();
        let mock = Arc::new(crate::guard::testkit::MockStore::new());
        mock.set_export_graph(serde_json::json!({
            "nodes": [
                {"id": "g1", "namespace": "global"},
                {"id": "n1", "namespace": "NeuroStrata"},
                {"id": "o1", "namespace": "other"}
            ],
            "links": [
                {"source": "g1", "target": "n1"},
                {"source": "g1", "target": "o1"},
                {"source": "n1", "target": "o1"}
            ]
        }));
        let state = state_with_store(&root, vec![], mock.clone()).await;
        let app = namespace_test_app(state);

        let graph = |uri: &'static str| {
            let app = app.clone();
            async move {
                let response = app
                    .oneshot(
                        axum::http::Request::builder()
                            .method(axum::http::Method::GET)
                            .uri(uri)
                            .body(axum::body::Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(response.status(), axum::http::StatusCode::OK, "{uri}");
                let body: serde_json::Value =
                    serde_json::from_str(&response_body(response).await).unwrap();
                let mut ids: Vec<String> = body["nodes"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|n| n["id"].as_str().unwrap().to_string())
                    .collect();
                ids.sort();
                (ids, body["links"].as_array().unwrap().len())
            }
        };

        // Absent and explicit `global` both select only the global rows.
        assert_eq!(graph("/graph").await, (vec!["g1".to_string()], 0));
        assert_eq!(
            graph("/graph?namespace=global").await,
            (vec!["g1".to_string()], 0)
        );
        // Selecting another namespace keeps global and adds that namespace,
        // never a third one.
        assert_eq!(
            graph("/graph?namespace=other").await,
            (vec!["g1".to_string(), "o1".to_string()], 1)
        );
    }

    // ---- POST /mesh/realtime (Phase 3a) ------------------------------------

    async fn mesh_realtime_state(
        root: &Path,
        store: Arc<dyn crate::traits::VectorStore>,
    ) -> AppState {
        let embedder = Arc::new(StubEmbedder { dimensions: 8 });
        let ingests = Arc::new(crate::ingest_jobs::IngestJobs::new());
        let watch_service = Arc::new(crate::ingest_watch::IngestWatchService::new(
            Box::new(crate::ingest_watch::TestEventSource::channel()),
            Arc::new(crate::ingest_watch::JsonFileRegistrationStore::new(
                root.join("watch_registrations.json"),
            )),
            Arc::new(crate::ingest_watch::IngestJobsTrigger::new(
                ingests.clone(),
                crate::parser::schema::ParserSchema::load(include_str!("schema.json"))
                    .expect("test schema loads"),
                embedder.clone(),
                store.clone(),
            )),
            root.to_path_buf(),
            vec![],
        ));
        AppState {
            embedder: embedder.clone(),
            vector_store: store.clone(),
            bus: Arc::new(crate::events::ThalamicBus::new(16)),
            ingests: ingests.clone(),
            shutdown: Arc::new(Mutex::new(None)),
            deduplication_checker: None,
            guard_validator: Arc::new(
                crate::guard::GuardValidator::new(store.clone(), embedder.clone(), "guard").await,
            ),
            startup_root: root.to_path_buf(),
            allowed_external_dirs: vec![],
            build: BuildInfo {
                version: env!("CARGO_PKG_VERSION"),
                exe_hash: 0,
                exe_len: 0,
                pid: std::process::id(),
                started_at: 0,
            },
            daemon_token: "test-daemon-token".to_string(),
            operator_token: "test-operator-token".to_string(),
            watch: watch_service,
            delivered: crate::context::delivered::DeliveredLedger::default(),
            mesh_nodes: Arc::new(Mutex::new(std::collections::BTreeMap::new())),
        }
    }

    fn mesh_realtime_app(state: AppState) -> Router {
        Router::new()
            .route("/mesh/realtime", post(handle_http_mesh_realtime))
            .with_state(state.clone())
            .layer(axum::middleware::from_fn_with_state(state, auth_middleware))
    }

    async fn mesh_realtime_post(
        app: &Router,
        body: serde_json::Value,
    ) -> (axum::http::StatusCode, serde_json::Value) {
        use tower::ServiceExt;
        let resp = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method(axum::http::Method::POST)
                    .uri("/mesh/realtime")
                    .header("authorization", "Bearer test-daemon-token")
                    .header("host", "127.0.0.1:34343")
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = resp.status();
        let text = response_body(resp).await;
        let json = serde_json::from_str(&text).unwrap_or(serde_json::Value::String(text));
        (status, json)
    }

    #[tokio::test]
    async fn mesh_realtime_http_reports_explicit_zero_and_refuses_bad_input() {
        let root = scratch_root("mesh-realtime-http-refusals");
        std::fs::create_dir_all(&root).unwrap();
        let store: Arc<dyn crate::traits::VectorStore> =
            Arc::new(crate::store::LadybugStore::for_testing(root.join("db"), 8).expect("open"));
        let state = mesh_realtime_state(&root, store).await;
        let app = mesh_realtime_app(state);

        let (status, json) =
            mesh_realtime_post(&app, serde_json::json!({ "action": "peers" })).await;
        assert_eq!(status, axum::http::StatusCode::OK, "{json}");
        assert_eq!(json["ok"], true);
        assert_eq!(json["running"], false);
        assert_eq!(json["peers_connected"], 0);
        assert_eq!(json["outbox_pending"], 0);
        assert_eq!(json["conflicts_unresolved"], 0);
        assert_eq!(json["active_leases"], 0);
        assert_eq!(json["frames_rejected"], 0);
        assert!(json["status_line"]
            .as_str()
            .unwrap()
            .contains("peers_connected: 0"));

        let (status, json) =
            mesh_realtime_post(&app, serde_json::json!({ "action": "bogus" })).await;
        assert_eq!(status, axum::http::StatusCode::BAD_REQUEST);
        assert_eq!(json["ok"], false);

        if !cfg!(feature = "nats-mesh") {
            let (status, json) = mesh_realtime_post(
                &app,
                serde_json::json!({ "action": "up", "nats_url": "nats://127.0.0.1:4222" }),
            )
            .await;
            assert_eq!(status, axum::http::StatusCode::BAD_REQUEST);
            assert!(
                json["error"].as_str().unwrap().contains("nats-mesh"),
                "{json}"
            );
        }

        let outside = std::env::temp_dir().join("neurostrata-mesh-realtime-outside");
        let (status, json) = mesh_realtime_post(
            &app,
            serde_json::json!({
                "action": "up",
                "base_root": outside.display().to_string(),
                "bind": "127.0.0.1:0"
            }),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::FORBIDDEN, "{json}");
        assert_eq!(json["ok"], false);
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn mesh_realtime_http_denies_non_admin_on_mutating_actions() {
        use tower::ServiceExt;
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _principal = crate::rebac::tests::EnvGuard::set("NEUROSTRATA_PRINCIPAL", "viewer-user");
        let _strict = crate::rebac::tests::EnvGuard::unset("NEUROSTRATA_STRICT_REBAC");
        let root = scratch_root("mesh-realtime-http-viewer-denied");
        std::fs::create_dir_all(&root).unwrap();
        let store: Arc<dyn crate::traits::VectorStore> =
            Arc::new(crate::store::LadybugStore::for_testing(root.join("db"), 8).expect("open"));
        let state = mesh_realtime_state(&root, store).await;
        let app = mesh_realtime_app(state);

        for body in [
            serde_json::json!({
                "action": "up",
                "base_root": root.display().to_string(),
                "bind": "127.0.0.1:0"
            }),
            serde_json::json!({
                "action": "join_token",
                "token": "nsmesh1-invalid-token",
                "base_root": root.display().to_string()
            }),
        ] {
            let response = app
                .clone()
                .oneshot(
                    axum::http::Request::builder()
                        .method(axum::http::Method::POST)
                        .uri("/mesh/realtime")
                        .header("authorization", "Bearer test-daemon-token")
                        .header("host", "127.0.0.1:34343")
                        .header("content-type", "application/json")
                        .header("x-neurostrata-principal", "admin")
                        .body(axum::body::Body::from(body.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                axum::http::StatusCode::FORBIDDEN,
                "non-admin principal must be denied on {body}"
            );
            let text = response_body(response).await;
            let json: serde_json::Value = serde_json::from_str(&text).unwrap();
            assert_eq!(json["ok"], false, "{json}");
        }

        let (status, json) =
            mesh_realtime_post(&app, serde_json::json!({ "action": "peers" })).await;
        assert_eq!(status, axum::http::StatusCode::OK, "{json}");
        assert_eq!(json["principal"], "viewer-user");
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn mesh_realtime_http_strict_rebac_denies_anonymous_on_mutating_actions() {
        use tower::ServiceExt;
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _strict = crate::rebac::tests::EnvGuard::set("NEUROSTRATA_STRICT_REBAC", "1");
        let _principal = crate::rebac::tests::EnvGuard::set("NEUROSTRATA_PRINCIPAL", "admin");
        let root = scratch_root("mesh-realtime-http-strict-rebac-anon");
        std::fs::create_dir_all(&root).unwrap();
        let store: Arc<dyn crate::traits::VectorStore> =
            Arc::new(crate::store::LadybugStore::for_testing(root.join("db"), 8).expect("open"));
        let state = mesh_realtime_state(&root, store).await;
        let app = mesh_realtime_app(state);
        let base_root = dunce::canonicalize(&root).unwrap().join("mesh");

        for body in [
            serde_json::json!({
                "action": "up",
                "base_root": base_root.display().to_string(),
                "bind": "127.0.0.1:0"
            }),
            serde_json::json!({
                "action": "join_token",
                "token": "nsmesh1-invalid-token",
                "base_root": base_root.display().to_string()
            }),
        ] {
            let response = app
                .clone()
                .oneshot(
                    axum::http::Request::builder()
                        .method(axum::http::Method::POST)
                        .uri("/mesh/realtime")
                        .header("authorization", "Bearer test-daemon-token")
                        .header("host", "127.0.0.1:34343")
                        .header("content-type", "application/json")
                        .body(axum::body::Body::from(body.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                axum::http::StatusCode::FORBIDDEN,
                "strict rebac anonymous must be denied on {body}"
            );
            let text = response_body(response).await;
            let json: serde_json::Value = serde_json::from_str(&text).unwrap();
            assert_eq!(json["ok"], false, "{json}");
            let err = json["error"].as_str().unwrap_or_default();
            assert!(
                err.contains("anonymous"),
                "error must mention anonymous: {json}"
            );
        }

        let (status, json) = mesh_realtime_post(
            &app,
            serde_json::json!({ "action": "peers", "base_root": base_root.display().to_string() }),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK, "{json}");
        assert_eq!(json["ok"], true, "{json}");
        assert_eq!(json["principal"], "anonymous", "{json}");
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn mesh_realtime_http_up_join_peers_persists_ladybug_rows() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _principal = crate::rebac::tests::EnvGuard::set("NEUROSTRATA_PRINCIPAL", "admin");
        let _strict = crate::rebac::tests::EnvGuard::unset("NEUROSTRATA_STRICT_REBAC");
        use crate::synaptic_mesh::frame::MeshPayloadKind;
        use crate::synaptic_mesh::manifest::Trust;
        use crate::synaptic_mesh::record::{
            Lifecycle, LifecycleState, MeshRecord, MESH_RECORD_SCHEMA_VERSION,
        };
        use chrono::Utc;
        use std::collections::BTreeMap;
        use uuid::Uuid;

        let root_a = scratch_root("mesh-realtime-http-a");
        let root_b = scratch_root("mesh-realtime-http-b");
        std::fs::create_dir_all(&root_a).unwrap();
        std::fs::create_dir_all(&root_b).unwrap();
        let base_a = dunce::canonicalize(&root_a).unwrap().join("mesh-a");
        let base_b = dunce::canonicalize(&root_b).unwrap().join("mesh-b");

        let db_b = root_b.join("db");
        let store_a: Arc<dyn crate::traits::VectorStore> = Arc::new(
            crate::store::LadybugStore::for_testing(root_a.join("db"), 8).expect("store A"),
        );
        store_a.init("default").await.unwrap();
        let store_b: Arc<dyn crate::traits::VectorStore> =
            Arc::new(crate::store::LadybugStore::for_testing(&db_b, 8).expect("store B"));
        store_b.init("default").await.unwrap();

        let state_a = mesh_realtime_state(&root_a, store_a.clone()).await;
        let state_b = mesh_realtime_state(&root_b, store_b.clone()).await;
        let app_a = mesh_realtime_app(state_a.clone());
        let app_b = mesh_realtime_app(state_b.clone());

        let (status, up) = mesh_realtime_post(
            &app_a,
            serde_json::json!({
                "action": "up",
                "mesh_id": "m-http-realtime",
                "bind": "127.0.0.1:0",
                "base_root": base_a.display().to_string(),
                "node_id": "node-a",
            }),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK, "{up}");
        assert_eq!(up["ok"], true);
        assert_eq!(up["mesh_id"], "m-http-realtime");
        let token = up["token"].as_str().expect("invite token").to_string();
        assert!(token.starts_with("nsmesh1"), "{token}");

        let (status, joined) = mesh_realtime_post(
            &app_b,
            serde_json::json!({
                "action": "join_token",
                "token": token,
                "base_root": base_b.display().to_string(),
            }),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK, "{joined}");
        assert_eq!(joined["ok"], true);
        assert_eq!(joined["mesh_id"], "m-http-realtime");

        let (status, peers) = mesh_realtime_post(
            &app_b,
            serde_json::json!({
                "action": "peers",
                "base_root": base_b.display().to_string(),
                "node_id": "node-b",
            }),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK, "{peers}");
        assert_eq!(peers["running"], true);
        let mut connected = false;
        for _ in 0..40 {
            let (_, peers) = mesh_realtime_post(
                &app_b,
                serde_json::json!({
                    "action": "peers",
                    "base_root": base_b.display().to_string(),
                    "node_id": "node-b",
                }),
            )
            .await;
            if peers["peers_connected"].as_u64() == Some(1) {
                connected = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert!(connected, "node B must report one connected peer");

        let node_a = state_a
            .mesh_nodes
            .lock()
            .unwrap()
            .get(&base_a)
            .cloned()
            .expect("node A retained");
        let node_b = state_b
            .mesh_nodes
            .lock()
            .unwrap()
            .get(&base_b)
            .cloned()
            .expect("node B retained");

        node_a
            .reactor
            .publish_payload(
                "default",
                vec![],
                MeshPayloadKind::TwinDelta {
                    twin_id: "twin-http-1".into(),
                    version: 1,
                    source: "sensor".into(),
                    rdf_patch: String::new(),
                    changed_variables: BTreeMap::from([("temp".into(), 42.5)]),
                },
            )
            .await
            .unwrap();

        let cog_id = Uuid::new_v4();
        let did_a = node_a.node_did.clone();
        node_a
            .reactor
            .publish_payload(
                "default",
                vec![],
                MeshPayloadKind::CognitiveDelta {
                    record: MeshRecord {
                        schema_version: MESH_RECORD_SCHEMA_VERSION.into(),
                        id: cog_id,
                        namespace: "default".into(),
                        memory_type: "fact".into(),
                        lifecycle: Lifecycle {
                            state: LifecycleState::Active,
                            created_at: Utc::now(),
                            created_by: did_a.clone(),
                            superseded_by: None,
                            archived_at: None,
                            tombstoned_at: None,
                        },
                        content: serde_json::json!("mesh-http-persisted fact"),
                        metadata: serde_json::json!({ "eligibility": "shareable" }),
                        rdf: None,
                        relationships: vec![],
                        update_id: Uuid::new_v4(),
                        bus_seq: None,
                        bus_generation: None,
                        applied_origins: Default::default(),
                        origin_mesh_epoch: 1,
                        trust: Trust::Trusted,
                        signature: None,
                        signer_did: Some(did_a),
                        public_key: None,
                        signature_scheme: None,
                        patch: None,
                    },
                    rdf_patch: String::new(),
                    concept_iris: vec![],
                    file_targets: vec![],
                },
            )
            .await
            .unwrap();

        let mut converged = false;
        for _ in 0..200 {
            let twin = store_b
                .get("default", "mesh-twin-twin-http-1")
                .await
                .unwrap();
            let cog = store_b.get("default", &cog_id.to_string()).await.unwrap();
            if twin.is_some() && cog.is_some() {
                converged = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert!(
            converged,
            "deltas published through the daemon route must persist in node B's store"
        );

        let (_, twin_row) = store_b
            .get("default", "mesh-twin-twin-http-1")
            .await
            .unwrap()
            .expect("twin row");
        assert_eq!(
            twin_row
                .metadata
                .pointer("/twin/variables/temp")
                .and_then(serde_json::Value::as_f64),
            Some(42.5)
        );
        assert!(twin_row.metadata.get("mesh").is_some_and(|m| !m.is_null()));
        let (_, cog_row) = store_b
            .get("default", &cog_id.to_string())
            .await
            .unwrap()
            .expect("cognitive row");
        assert_eq!(cog_row.memory_type, "fact");
        assert!(cog_row.metadata.get("mesh").is_some_and(|m| !m.is_null()));

        // Durability across process handles: stop nodes, drop every store
        // handle, reopen at the same path.
        node_a.stop_and_wait().await;
        node_b.stop_and_wait().await;
        crate::synaptic_mesh::forget_active_mesh_node(&base_a);
        crate::synaptic_mesh::forget_active_mesh_node(&base_b);
        drop(node_a);
        drop(node_b);
        state_a.mesh_nodes.lock().unwrap().clear();
        state_b.mesh_nodes.lock().unwrap().clear();
        drop(app_a);
        drop(app_b);
        drop(state_a);
        drop(state_b);
        drop(store_a);
        drop(store_b);

        let reopened =
            crate::store::LadybugStore::for_testing(&db_b, 8).expect("reopen receiving store");
        reopened.init("default").await.unwrap();
        let (_, twin_row) = reopened
            .get("default", "mesh-twin-twin-http-1")
            .await
            .unwrap()
            .expect("twin row survives reopen");
        assert_eq!(
            twin_row
                .metadata
                .pointer("/twin/variables/temp")
                .and_then(serde_json::Value::as_f64),
            Some(42.5)
        );
        assert!(twin_row.metadata.get("mesh").is_some_and(|m| !m.is_null()));
        let (_, cog_row) = reopened
            .get("default", &cog_id.to_string())
            .await
            .unwrap()
            .expect("cognitive row survives reopen");
        assert!(cog_row.metadata.get("mesh").is_some_and(|m| !m.is_null()));
    }
}
