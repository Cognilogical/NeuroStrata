//! One generation-bracketed row read, shared by the AC4 precheck and the
//! doctor.
//!
//! Both callers need the same thing: rows that are provably consistent with
//! the namespace's active-generation state. The row read alone cannot prove
//! that (an ingest may publish while it runs), so it is bracketed by two
//! row-pinned snapshots of `(source_key, active_generation,
//! publication_version)` and accepted only when the pair is equal. The
//! publication version is what catches an A→B→A flip that restores the same
//! generation number.
//!
//! The callers differ in one deliberate way, expressed as [`RowReadRetry`]:
//! the precheck is fail-fast (its error blocks completion), while the doctor
//! retries a transient row-read error inside the same bounded bracket so a
//! single hiccup does not lose its target section. A snapshot error follows
//! the same policy: FailFast returns it immediately as terminal, while Retry
//! retries it within the bounded backoff before surfacing it.

use std::collections::HashSet;
use std::future::Future;
use std::time::Duration;

use crate::traits::{SearchResult, VectorStore};

/// Bounded backoff for a retried row read. A persistent failure must not
/// hot-loop 8 full-namespace reads per snapshot; the cap keeps the total
/// wait small while giving a transient fault time to clear.
const ROW_READ_RETRY_BASE_MS: u64 = 25;
const ROW_READ_RETRY_MAX_MS: u64 = 200;

/// Default bound on bracket attempts for both the doctor and the AC4 precheck.
/// Kept here so the shared helper's callers cannot drift on the bound.
pub(crate) const DEFAULT_MAX_ATTEMPTS: usize = 8;

pub(crate) fn row_read_retry_delay(attempt: usize) -> Duration {
    let shift = attempt.saturating_sub(1).min(4) as u32;
    let delay_ms = ROW_READ_RETRY_BASE_MS
        .saturating_mul(1u64 << shift)
        .min(ROW_READ_RETRY_MAX_MS);
    Duration::from_millis(delay_ms)
}

/// How a row-read error inside the bracket is treated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowReadRetry {
    /// Return the error immediately (the AC4 precheck blocks on it).
    FailFast,
    /// Retry within the bounded bracket (the doctor's diagnostic read).
    Retry,
}

/// Why a bracket produced no consistent row set.
///
/// Not `PartialEq`: [`BracketFailure::Unstable`] carries the rows it read, and
/// a row carries an `f32` score, so identity is matched by variant in tests.
#[derive(Debug, Clone)]
pub enum BracketFailure {
    /// The active-generation snapshot failed terminally: FailFast returns the
    /// first error, and Retry returns it once the bounded attempts are spent.
    Snapshot {
        error: String,
        attempts: usize,
        row_reads: usize,
    },
    /// The row read failed and the policy returned it (fail-fast), or every
    /// attempt failed (retry exhausted).
    RowRead {
        error: String,
        attempts: usize,
        row_reads: usize,
    },
    /// Every attempt saw the generation state move across the row read.
    /// Carries the last rows that were read, so a caller that may still show
    /// them (unpinned) does not lose a whole namespace read to a flip.
    Unstable {
        rows: Vec<SearchResult>,
        attempts: usize,
        row_reads: usize,
        max_attempts: usize,
    },
}

/// A row set pinned to one active-generation state.
#[derive(Debug)]
pub struct BracketedRows {
    /// The rows read between the two equal snapshots, in store order.
    pub rows: Vec<SearchResult>,
    /// The generation numbers of the pinned snapshot.
    pub active_generations: HashSet<u64>,
    /// The full pinned `(source_key, generation, version)` rows, sorted.
    pub pinned: Vec<(String, u64, u64)>,
}

/// One active-generation snapshot, sorted for order-independent equality.
///
/// `Ok(None)` means the read failed but another attempt will follow (retry
/// policy only); the caller just starts the next attempt. A terminal failure is
/// returned as [`BracketFailure::Snapshot`] -- a store-contract failure, not a
/// row-read error, so it keeps its own variant.
async fn read_snapshot(
    store: &dyn VectorStore,
    namespace: &str,
    row_read_retry: RowReadRetry,
    attempts: usize,
    max_attempts: usize,
    row_reads: usize,
    context: &str,
) -> Result<Option<Vec<(String, u64, u64)>>, BracketFailure> {
    match store.active_generation_snapshot(namespace).await {
        Ok(mut snapshot) => {
            snapshot.sort();
            Ok(Some(snapshot))
        }
        Err(error) if row_read_retry == RowReadRetry::Retry && attempts < max_attempts => {
            if !context.is_empty() {
                tracing::debug!(
                    "{context} bracket attempt {attempts}/{max_attempts} for '{namespace}': generation snapshot failed: {error}; retrying"
                );
            }
            tokio::time::sleep(row_read_retry_delay(attempts)).await;
            Ok(None)
        }
        Err(error) => Err(BracketFailure::Snapshot {
            error: error.to_string(),
            attempts,
            row_reads,
        }),
    }
}

/// Read rows between two equal active-generation snapshots, retrying the whole
/// bracket when the state moves.
///
/// `context` names the caller in retry debug logs; pass `""` for a caller that
/// wants none. `read_rows` is re-run on every attempt, so it must observe the
/// store afresh rather than replay a cached vector.
pub async fn bracket_generation_rows<F, Fut>(
    store: &dyn VectorStore,
    namespace: &str,
    max_attempts: usize,
    row_read_retry: RowReadRetry,
    context: &str,
    mut read_rows: F,
) -> Result<BracketedRows, BracketFailure>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<Vec<SearchResult>, String>>,
{
    let mut attempts = 0usize;
    let mut row_reads = 0usize;
    let mut last_row_error: Option<String> = None;
    let mut last_rows: Option<Vec<SearchResult>> = None;
    for _ in 0..max_attempts {
        attempts += 1;
        // The store sorts snapshot rows; the helper sorts defensively so
        // equality stays order-independent rather than depending on the
        // engine's row order.
        let Some(before) = read_snapshot(
            store,
            namespace,
            row_read_retry,
            attempts,
            max_attempts,
            row_reads,
            context,
        )
        .await?
        else {
            continue;
        };
        row_reads += 1;
        let rows = match read_rows().await {
            Ok(rows) => {
                // A later successful read means the earlier row-read error did
                // not cause the terminal outcome; only generation churn can.
                last_row_error = None;
                rows
            }
            Err(error) => {
                if row_read_retry == RowReadRetry::FailFast {
                    return Err(BracketFailure::RowRead {
                        error,
                        attempts,
                        row_reads,
                    });
                }
                if !context.is_empty() {
                    tracing::debug!(
                        "{context} bracket attempt {attempts}/{max_attempts} for '{namespace}': row read failed: {error}"
                    );
                }
                last_row_error = Some(error);
                // Back off only when another attempt will follow; sleeping after
                // the final attempt wastes budget and contradicts the contract.
                if attempts < max_attempts {
                    tokio::time::sleep(row_read_retry_delay(attempts)).await;
                }
                continue;
            }
        };
        let Some(after) = read_snapshot(
            store,
            namespace,
            row_read_retry,
            attempts,
            max_attempts,
            row_reads,
            context,
        )
        .await?
        else {
            continue;
        };
        if before == after {
            return Ok(BracketedRows {
                rows,
                active_generations: after.iter().map(|(_, generation, _)| *generation).collect(),
                pinned: after,
            });
        }
        last_rows = Some(rows);
        if !context.is_empty() {
            tracing::debug!(
                "{context} bracket attempt {attempts}/{max_attempts} for '{namespace}': generation state moved during the row read; retrying"
            );
        }
        // A flip must not hot-loop the whole namespace read: back off like a
        // row-read retry, and never sleep after the final attempt.
        if attempts < max_attempts {
            tokio::time::sleep(row_read_retry_delay(attempts)).await;
        }
    }
    if let Some(error) = last_row_error {
        return Err(BracketFailure::RowRead {
            error,
            attempts,
            row_reads,
        });
    }
    Err(BracketFailure::Unstable {
        rows: last_rows.unwrap_or_default(),
        attempts,
        row_reads,
        max_attempts,
    })
}

#[cfg(test)]
mod tests {
    use super::{BracketFailure, RowReadRetry, bracket_generation_rows, row_read_retry_delay};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    /// The backoff is bounded and deterministic: 25, 50, 100, 200, then capped.
    /// A removal or constant change that hot-loops persistent row-read failures
    /// must fail this test.
    #[test]
    fn row_read_retry_delay_sequence_is_bounded_and_exponential() {
        let expected = [25, 50, 100, 200, 200, 200, 200, 200];
        let actual: Vec<u64> = (1..=8)
            .map(|attempt| row_read_retry_delay(attempt).as_millis() as u64)
            .collect();
        assert_eq!(
            actual, expected,
            "retry backoff must stay bounded at 200ms after the ramp"
        );
        assert_eq!(row_read_retry_delay(usize::MAX), Duration::from_millis(200));
    }

    /// Paused time: any sleep advances virtual time, so exact zero proves
    /// fail-fast neither retries nor sleeps. Counts alone cannot see a sleep.
    #[tokio::test(start_paused = true)]
    async fn fail_fast_row_read_does_not_retry_or_sleep() {
        let store = Arc::new(crate::guard::testkit::MockStore::new());
        store.set_active_sources(vec![("src/a.rs".to_string(), 1)]);
        let reads = Arc::new(AtomicUsize::new(0));
        let reads_seen = Arc::clone(&reads);
        let started = tokio::time::Instant::now();
        let err = bracket_generation_rows(
            store.as_ref(),
            "ns",
            8,
            RowReadRetry::FailFast,
            "test",
            || {
                let reads = Arc::clone(&reads_seen);
                async move {
                    reads.fetch_add(1, Ordering::SeqCst);
                    Err::<Vec<crate::traits::SearchResult>, _>("boom".to_string())
                }
            },
        )
        .await
        .expect_err("fail-fast must surface the row-read error");
        let elapsed = started.elapsed();
        match err {
            BracketFailure::RowRead {
                attempts,
                row_reads,
                ..
            } => {
                assert_eq!(attempts, 1, "fail-fast must not retry");
                assert_eq!(row_reads, 1, "fail-fast must not retry the row read");
            }
            other => panic!("expected RowRead, got {other:?}"),
        }
        assert_eq!(reads.load(Ordering::SeqCst), 1);
        assert_eq!(
            elapsed,
            Duration::ZERO,
            "fail-fast must not sleep; any sleep would advance paused time"
        );
    }

    /// Paused time advances exactly by the sleeps that actually run, so these
    /// are exact assertions, not wall-clock ceilings: deterministic under load.
    #[tokio::test(start_paused = true)]
    async fn retry_row_read_backs_off_then_recovers() {
        let store = Arc::new(crate::guard::testkit::MockStore::new());
        store.set_active_sources(vec![("src/a.rs".to_string(), 1)]);
        let reads = Arc::new(AtomicUsize::new(0));
        let reads_seen = Arc::clone(&reads);
        let started = tokio::time::Instant::now();
        let out =
            bracket_generation_rows(store.as_ref(), "ns", 8, RowReadRetry::Retry, "test", || {
                let reads = Arc::clone(&reads_seen);
                async move {
                    let n = reads.fetch_add(1, Ordering::SeqCst) + 1;
                    if n == 1 {
                        Err("transient".to_string())
                    } else {
                        Ok(vec![])
                    }
                }
            })
            .await
            .expect("retry path must recover after a transient row-read failure");
        let elapsed = started.elapsed();
        assert_eq!(reads.load(Ordering::SeqCst), 2);
        assert_eq!(
            elapsed,
            row_read_retry_delay(1),
            "the retry path sleeps exactly the first delay before the next attempt"
        );
        assert_eq!(out.rows.len(), 0);
    }

    /// The sleep is skipped after the final attempt. With a 4-attempt bound the
    /// guarded path sleeps 25+50+100 = 175 ms; dropping the
    /// `attempts < max_attempts` guard adds the 200 ms final sleep (375 ms).
    /// Under paused time the elapsed value is exact, so the assertion
    /// discriminates the guard instead of tolerating it.
    #[tokio::test(start_paused = true)]
    async fn persistent_row_read_failure_does_not_sleep_after_the_final_attempt() {
        let store = Arc::new(crate::guard::testkit::MockStore::new());
        store.set_active_sources(vec![("src/a.rs".to_string(), 1)]);
        let started = tokio::time::Instant::now();
        let err = bracket_generation_rows(
            store.as_ref(),
            "ns",
            4,
            RowReadRetry::Retry,
            "test",
            || async { Err::<Vec<crate::traits::SearchResult>, _>("boom".to_string()) },
        )
        .await
        .expect_err("a persistent row-read failure surfaces");
        let elapsed = started.elapsed();
        let expected = row_read_retry_delay(1) + row_read_retry_delay(2) + row_read_retry_delay(3);
        assert_eq!(
            elapsed, expected,
            "only retries followed by another attempt sleep: got {elapsed:?}, expected {expected:?}"
        );
        match err {
            BracketFailure::RowRead {
                attempts,
                row_reads,
                ..
            } => {
                assert_eq!(attempts, 4);
                assert_eq!(row_reads, 4);
            }
            other => panic!("expected RowRead, got {other:?}"),
        }
    }

    /// A generation flip on every attempt backs off like a row-read retry
    /// instead of hot-looping the whole namespace read, and the final attempt
    /// never sleeps.
    #[tokio::test(start_paused = true)]
    async fn unstable_bracket_backs_off_between_attempts() {
        let store = crate::guard::testkit::MockStore::new();
        store.set_active_generation_snapshot_seq(vec![
            vec![("k".to_string(), 1, 1)],
            vec![("k".to_string(), 2, 2)],
            vec![("k".to_string(), 3, 3)],
            vec![("k".to_string(), 4, 4)],
            vec![("k".to_string(), 5, 5)],
            vec![("k".to_string(), 6, 6)],
        ]);
        let started = tokio::time::Instant::now();
        let err =
            bracket_generation_rows(&store, "ns", 3, RowReadRetry::FailFast, "test", || async {
                Ok::<Vec<crate::traits::SearchResult>, String>(Vec::new())
            })
            .await
            .expect_err("a flip on every attempt is unstable");
        assert_eq!(
            started.elapsed(),
            row_read_retry_delay(1) + row_read_retry_delay(2),
            "only the two retried attempts sleep"
        );
        match err {
            BracketFailure::Unstable {
                attempts,
                row_reads,
                max_attempts,
                ..
            } => {
                assert_eq!((attempts, row_reads, max_attempts), (3, 3, 3));
            }
            other => panic!("expected Unstable, got {other:?}"),
        }
    }

    /// A snapshot fault that clears retries under the retry policy, and the
    /// retry sleeps the same bounded backoff as a row-read retry.
    #[tokio::test(start_paused = true)]
    async fn transient_snapshot_error_retries_then_recovers() {
        let store = crate::guard::testkit::MockStore::new();
        store.set_active_sources(vec![("src/a.rs".to_string(), 1)]);
        store.fail_active_generation_snapshot_times(1);
        let started = tokio::time::Instant::now();
        let out = bracket_generation_rows(&store, "ns", 3, RowReadRetry::Retry, "test", || async {
            Ok::<Vec<crate::traits::SearchResult>, String>(Vec::new())
        })
        .await
        .expect("a transient snapshot fault clears on retry");
        assert_eq!(out.rows.len(), 0);
        assert_eq!(
            started.elapsed(),
            row_read_retry_delay(1),
            "the snapshot retry backs off like a row-read retry"
        );
    }

    /// Under fail-fast a snapshot fault is terminal: no retry and no sleep.
    #[tokio::test(start_paused = true)]
    async fn fail_fast_snapshot_error_is_terminal_without_retry() {
        let store = crate::guard::testkit::MockStore::new();
        store.set_active_sources(vec![("src/a.rs".to_string(), 1)]);
        store.fail_active_generation_snapshot_times(1);
        let started = tokio::time::Instant::now();
        let err =
            bracket_generation_rows(&store, "ns", 3, RowReadRetry::FailFast, "test", || async {
                Ok::<Vec<crate::traits::SearchResult>, String>(Vec::new())
            })
            .await
            .expect_err("fail-fast surfaces the snapshot error");
        assert!(matches!(err, BracketFailure::Snapshot { .. }), "{err:?}");
        assert_eq!(
            started.elapsed(),
            Duration::ZERO,
            "fail-fast must not sleep"
        );
    }
}
