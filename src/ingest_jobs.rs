//! Keeps a directory ingest running when the caller that asked for it leaves.
//!
//! Ingestion used to run inside the request handler. axum drops that future the
//! moment the client disconnects, so a caller that timed out, or a window that
//! was closed, took the walk down with it -- part-built, before `relink_edges`,
//! and therefore with every GOVERNS edge missing. Nothing recorded that it had
//! happened: the daemon stayed healthy and idle, and the only symptom was a
//! graph that looked wrong (bead neurostrata-7ej).
//!
//! The walk now belongs to a task of its own. Requests wait on it and report
//! what it did, but leaving no longer stops it.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use serde::Serialize;
use tokio::sync::watch;

use crate::parser::ingest::IngestObserver;
use crate::parser::schema::ParserSchema;
use crate::traits::{Embedder, VectorStore};
use crate::util::lock_or_err;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum IngestState {
    Running,
    Finished,
    Failed,
}

/// What a walk has done so far. Reported while it runs, and kept afterwards so
/// asking about a namespace tells you how its last ingest ended.
#[derive(Clone, Debug, Serialize)]
pub struct IngestProgress {
    pub namespace: String,
    pub dir: String,
    pub state: IngestState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub files_ingested: usize,
    pub files_skipped: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub skip_reasons: Vec<String>,
    pub symbols_ingested: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relinked_edges: Option<usize>,
    pub started_unix: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_unix: Option<u64>,
}

impl IngestProgress {
    fn started(namespace: &str, dir: &str) -> Self {
        Self {
            namespace: namespace.to_string(),
            dir: dir.to_string(),
            state: IngestState::Running,
            error: None,
            files_ingested: 0,
            files_skipped: 0,
            skip_reasons: Vec::new(),
            symbols_ingested: 0,
            last_file: None,
            relinked_edges: None,
            started_unix: now_unix(),
            finished_unix: None,
        }
    }
}

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Turns the walk's callbacks into something a waiting request can read.
struct ProgressReporter {
    tx: watch::Sender<IngestProgress>,
}

impl IngestObserver for ProgressReporter {
    fn file_ingested(&self, path: &str, symbols: usize) {
        self.tx.send_modify(|progress| {
            progress.files_ingested += 1;
            progress.symbols_ingested += symbols;
            progress.last_file = Some(path.to_string());
        });
    }

    fn file_skipped(&self, path: &str, reason: &str) {
        self.tx.send_modify(|progress| {
            progress.files_skipped += 1;
            if progress.skip_reasons.len() < 10 {
                progress.skip_reasons.push(format!("{path}: {reason}"));
            }
        });
    }

    fn relinked(&self, edges: usize) {
        self.tx
            .send_modify(|progress| progress.relinked_edges = Some(edges));
    }

    fn version_gate_tripped(&self, _prev: &str, _current: &str) {
        // The warning is emitted once in ingest_directory itself so it covers
        // every caller, including those with no observer.
    }
}

/// The walk a caller should wait on instead of starting one, if there is one.
///
/// Attaching is right only for the same directory. A caller naming a different
/// one used to be attached anyway, and was then told its directory had been
/// ingested when nothing had walked it. It cannot start a second walk either:
/// that would clear what the first is rebuilding.
fn attach_to_running(
    jobs: &HashMap<String, watch::Receiver<IngestProgress>>,
    namespace: &str,
    canonical_dir: &str,
) -> anyhow::Result<Option<watch::Receiver<IngestProgress>>> {
    let Some(rx) = jobs.get(namespace) else {
        return Ok(None);
    };
    let running_dir = {
        let progress = rx.borrow();
        if progress.state != IngestState::Running {
            return Ok(None);
        }
        progress.dir.clone()
    };
    // Both running_dir and canonical_dir are pre-canonicalized outside the
    // lock, so direct string comparison suffices — no filesystem I/O here.
    if running_dir == canonical_dir {
        Ok(Some(rx.clone()))
    } else {
        Err(anyhow::anyhow!(
            "namespace '{}' is already ingesting {}; wait for that to finish before ingesting {} into it",
            namespace,
            running_dir,
            canonical_dir
        ))
    }
}

/// One walk per namespace, owned here rather than by whoever asked for it.
#[derive(Default)]
pub struct IngestJobs {
    /// Keyed by namespace. An entry outlives its walk, which costs one receiver
    /// per namespace and keeps the check below a single lookup.
    jobs: Mutex<HashMap<String, watch::Receiver<IngestProgress>>>,
}

impl IngestJobs {
    pub fn new() -> Self {
        Self::default()
    }

    /// Runs the ingest and waits for it, or waits for the one already running.
    ///
    /// Two walks over one namespace must never overlap: ingestion begins by
    /// deleting every row it is about to rebuild, so the second would clear
    /// what the first had done. A caller that gave up and retried used to
    /// produce exactly that pair.
    pub async fn run(
        self: &Arc<Self>,
        namespace: &str,
        dir: &str,
        schema: ParserSchema,
        embedder: Arc<dyn Embedder>,
        vector_store: Arc<dyn VectorStore>,
    ) -> anyhow::Result<IngestProgress> {
        // Mirror the ingest-level refusal before this layer canonicalizes the
        // directory or registers a job. A reserved destination must not reach
        // the filesystem or the registry at all, and the ordering is the point.
        if crate::traits::is_reserved_ingest_destination(namespace) {
            anyhow::bail!(
                "ingest destination uses the reserved internal staging namespace '{}'; choose a different namespace",
                namespace
            );
        }

        // Canonicalize the incoming root before acquiring the jobs registry
        // mutex. NFS mounts or slow filesystems would stall every other job
        // if this happened inside the critical section.
        let canonical_dir = {
            let dir = dir.to_string();
            tokio::task::spawn_blocking(move || {
                dunce::canonicalize(&dir)
                    .map(|p| p.to_string_lossy().to_string())
                    .unwrap_or_else(|_| dir)
            })
            .await
            .map_err(|e| anyhow::anyhow!("failed to resolve directory: {}", e))?
        };

        let mut rx = {
            let mut jobs = match lock_or_err(&self.jobs) {
                Ok(jobs) => jobs,
                Err(error) => {
                    tracing::error!("IngestJobs::run: jobs registry mutex is poisoned: {error}");
                    return Err(error.into());
                }
            };

            if let Some(running) = attach_to_running(&jobs, namespace, &canonical_dir)? {
                running
            } else {
                let (tx, rx) = watch::channel(IngestProgress::started(namespace, &canonical_dir));
                jobs.insert(namespace.to_string(), rx.clone());

                let namespace = namespace.to_string();
                let dir = canonical_dir;

                // Detached deliberately. tokio::spawn keeps running when its
                // JoinHandle is dropped, which is what makes a disconnect stop
                // mattering: the request goes, the walk does not.
                tokio::spawn(crate::store::ladybug::as_current_caller(async move {
                    let reporter: Arc<dyn IngestObserver> =
                        Arc::new(ProgressReporter { tx: tx.clone() });

                    let outcome = crate::parser::ingest::ingest_directory(
                        std::path::Path::new(&dir),
                        &schema,
                        embedder,
                        vector_store,
                        &namespace,
                        Some(reporter),
                        &[],
                    )
                    .await;

                    tx.send_modify(|progress| {
                        progress.finished_unix = Some(now_unix());
                        match &outcome {
                            Ok(()) => progress.state = IngestState::Finished,
                            Err(e) => {
                                progress.state = IngestState::Failed;
                                progress.error = Some(e.to_string());
                            }
                        }
                    });
                }));

                rx
            }
        };

        loop {
            // Cloned out rather than held: the borrow guard must not be alive
            // across the await below.
            let progress = rx.borrow_and_update().clone();
            match progress.state {
                IngestState::Finished => return Ok(progress),
                IngestState::Failed => {
                    return Err(anyhow::anyhow!(
                        progress
                            .error
                            .unwrap_or_else(|| "ingestion failed".to_string())
                    ));
                }
                IngestState::Running => {}
            }

            if rx.changed().await.is_err() {
                // The task went away without reporting, which a panic inside it
                // would do. Say so rather than report success.
                return Err(anyhow::anyhow!(
                    "the ingest of namespace '{}' ended without reporting a result",
                    namespace
                ));
            }
        }
    }

    /// Waits until no walk is running, or until `limit` passes, and says which.
    ///
    /// A walk is detached from the request that started it, so graceful shutdown
    /// does not wait for it on its own. Without this the daemon checkpointed
    /// and exited mid-walk, and the runtime dropped the walk after it had
    /// cleared the namespace but before it had rebuilt or relinked it.
    pub async fn wait_idle(&self, limit: std::time::Duration) -> bool {
        // Snapshot into owned values in a finished statement: the jobs
        // guard is !Send, so it must be dropped before any await below,
        // otherwise this future cannot be sent to `tokio::spawn` callers.
        let receivers: Option<Vec<watch::Receiver<IngestProgress>>> = match lock_or_err(&self.jobs)
        {
            Ok(jobs) => Some(jobs.values().cloned().collect()),
            Err(error) => {
                tracing::error!("IngestJobs::wait_idle: jobs registry mutex is poisoned: {error}");
                None
            }
        };
        let receivers = match receivers {
            Some(receivers) => receivers,
            None => {
                // A poisoned registry cannot confirm idleness, but returning
                // at once would shortcut the caller's shutdown budget to
                // zero and drop a detached walk that might still finish in
                // that window (the walk owns its progress channel; only the
                // registry snapshot is lost). Wait the budget out, then
                // report not-idle: the caller warns and proceeds exactly as
                // it does for a walk that outlives its limit.
                tokio::time::sleep(limit).await;
                return false;
            }
        };

        let all_finished = async move {
            for mut rx in receivers {
                loop {
                    let running = rx.borrow_and_update().state == IngestState::Running;
                    // A sender that has gone cannot report any more progress.
                    if !running || rx.changed().await.is_err() {
                        break;
                    }
                }
            }
        };

        tokio::time::timeout(limit, all_finished).await.is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn progress(state: IngestState) -> IngestProgress {
        let mut progress = IngestProgress::started("ns", "dir");
        progress.state = state;
        progress
    }

    /// A walk that is still running is what a second caller attaches to, so the
    /// state a live entry reports has to be readable while it runs.
    #[test]
    fn a_live_walk_reports_that_it_is_running() {
        let jobs = IngestJobs::new();
        let (tx, rx) = watch::channel(progress(IngestState::Running));
        jobs.jobs.lock().unwrap().insert("ns".to_string(), rx);

        let running = |jobs: &IngestJobs| {
            jobs.jobs
                .lock()
                .unwrap()
                .get("ns")
                .is_some_and(|rx| rx.borrow().state == IngestState::Running)
        };

        assert!(running(&jobs));

        tx.send_modify(|progress| {
            progress.state = IngestState::Failed;
            progress.error = Some("no such directory".to_string());
        });

        // Finished, so the next caller starts a walk rather than attaching to
        // one that has already ended.
        assert!(!running(&jobs));
    }

    /// Progress is what a caller reads instead of waiting, so the counts have
    /// to accumulate across files rather than report only the last one.
    #[test]
    fn progress_accumulates_over_the_walk() {
        let (tx, rx) = watch::channel(progress(IngestState::Running));
        let reporter = ProgressReporter { tx };

        reporter.file_ingested("src/a.rs", 3);
        reporter.file_ingested("src/b.rs", 4);
        reporter.relinked(20);

        let progress = rx.borrow();
        assert_eq!(progress.files_ingested, 2);
        assert_eq!(progress.symbols_ingested, 7);
        assert_eq!(progress.last_file.as_deref(), Some("src/b.rs"));
        assert_eq!(progress.relinked_edges, Some(20));
    }

    #[test]
    fn progress_counts_skipped_files_without_echoing_a_secret() {
        let (tx, rx) = watch::channel(progress(IngestState::Running));
        let reporter = ProgressReporter { tx };
        reporter.file_skipped("src/clean.rs", "ERROR [SECURITY]: password");
        reporter.file_skipped("docs/guide.md", "ERROR [SECURITY]: github_pat");
        let progress = rx.borrow();
        assert_eq!(progress.files_skipped, 2);
        assert_eq!(progress.skip_reasons.len(), 2);
        assert!(progress.skip_reasons[0].contains("src/clean.rs"));
    }

    #[tokio::test]
    async fn shutdown_waits_for_a_running_walk_but_not_past_its_limit() {
        let jobs = IngestJobs::new();
        let (tx, rx) = watch::channel(progress(IngestState::Running));
        jobs.jobs.lock().unwrap().insert("ns".to_string(), rx);

        assert!(
            !jobs.wait_idle(std::time::Duration::from_millis(20)).await,
            "a walk still running outlasts a short limit"
        );

        let finish = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            tx.send_modify(|progress| progress.state = IngestState::Finished);
        });
        assert!(
            jobs.wait_idle(std::time::Duration::from_secs(5)).await,
            "and is waited for until it finishes"
        );
        finish.await.expect("the walk reports its end");
    }

    struct NoopEmbedder;

    #[async_trait::async_trait]
    impl Embedder for NoopEmbedder {
        async fn embed(&self, _text: &str) -> anyhow::Result<Vec<f32>> {
            Ok(vec![0.0; 4])
        }

        fn dimensions(&self) -> usize {
            4
        }
    }

    /// The jobs layer refuses a reserved destination before it canonicalizes
    /// the directory or registers a job, mirroring the ingest guard so no
    /// caller can reach the walk through this path (issue #417).
    #[tokio::test]
    async fn reserved_destination_is_rejected_before_directory_or_job_registry_work() {
        let db = std::env::temp_dir().join(format!("ns-reserved-jobs-db-{}", uuid::Uuid::new_v4()));
        let store: Arc<dyn VectorStore> =
            Arc::new(crate::store::LadybugStore::for_testing(&db, 4).expect("open temp database"));
        let jobs = Arc::new(IngestJobs::new());
        // The path deliberately does not exist: a reserved namespace must be
        // refused for being reserved, not for being an unreadable directory.
        let missing =
            std::env::temp_dir().join(format!("ns-reserved-jobs-missing-{}", uuid::Uuid::new_v4()));
        let schema =
            ParserSchema::load(include_str!("schema.json")).expect("shipped schema parses");

        let error = jobs
            .run(
                "__neurostrata_ingest_stage__probe",
                missing.to_str().expect("utf-8 path"),
                schema,
                Arc::new(NoopEmbedder),
                store,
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
            jobs.jobs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_empty(),
            "no job is registered for a reserved destination"
        );

        std::fs::remove_dir_all(&db).ok();
    }

    #[test]
    fn a_second_directory_for_a_running_namespace_is_refused() {
        let mut jobs = HashMap::new();
        let (_tx, rx) = watch::channel(IngestProgress::started("ns", "/projects/a"));
        jobs.insert("ns".to_string(), rx);

        assert!(
            attach_to_running(&jobs, "ns", "/projects/a")
                .unwrap()
                .is_some(),
            "the same directory waits on the walk already running"
        );
        let refused = attach_to_running(&jobs, "ns", "/projects/b")
            .unwrap_err()
            .to_string();
        assert!(refused.contains("/projects/a"), "{}", refused);
        assert!(
            attach_to_running(&jobs, "other", "/projects/b")
                .unwrap()
                .is_none(),
            "another namespace starts its own"
        );
    }

    /// Both registry readers must treat poisoning as a failed operation: the
    /// `Result`-returning `run` propagates it, and `wait_idle` degrades to
    /// false. Neither may recover the registry and start a walk against
    /// half-mutated state.
    #[tokio::test]
    async fn poisoned_lock_returns_error_not_panic() {
        let jobs = Arc::new(IngestJobs::new());
        let poisoner = Arc::clone(&jobs);
        let handle = std::thread::spawn(move || {
            let _guard = poisoner.jobs.lock().expect("jobs registry lock");
            panic!("poison the ingest jobs registry on purpose");
        });
        assert!(handle.join().is_err(), "the poisoner must unwind");

        let dir = tempfile::tempdir().expect("temp dir");
        let schema = ParserSchema {
            languages: HashMap::new(),
        };
        let embedder: Arc<dyn Embedder> = Arc::new(crate::guard::testkit::StubEmbedder);
        let store: Arc<dyn VectorStore> = Arc::new(crate::guard::testkit::MockStore::new());

        let error = jobs
            .run(
                "poisoned-ns",
                dir.path().to_str().expect("utf-8 temp path"),
                schema,
                embedder,
                store,
            )
            .await
            .expect_err("run must propagate the poisoned-lock error");
        assert!(
            error.to_string().contains("poisoned"),
            "run error must name poisoning: {error}"
        );
        let wait_started = std::time::Instant::now();
        assert!(
            !jobs.wait_idle(std::time::Duration::from_millis(50)).await,
            "wait_idle must degrade to false on a poisoned registry"
        );
        assert!(
            wait_started.elapsed() >= std::time::Duration::from_millis(40),
            "wait_idle on a poisoned registry must wait out the caller's \
             budget, not shortcut shutdown to zero: {:?}",
            wait_started.elapsed()
        );
    }
}
