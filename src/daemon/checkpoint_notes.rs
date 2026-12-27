//! What the daemon's checkpoint loops print about a checkpoint that did not
//! run: a failure, or a skip because checkpoints are latched off.

use crate::store::ladybug::checkpoint::{is_checkpoint_skip, latching_failure};
use crate::util::stderr_line;
use std::time::Duration;

/// The periodic loop's running count of failures, and whether it has noted
/// that checkpoints are skipped.
#[derive(Default)]
pub(super) struct PeriodicNotes {
    failures: u32,
    skip_noted: bool,
}

impl PeriodicNotes {
    /// A checkpoint succeeded: say so if earlier ones failed, and start over.
    pub(super) fn succeeded(&mut self) {
        if self.failures > 0 {
            stderr_line(format_args!(
                "Checkpoint succeeded after {} failed attempts; those writes are on disk now.",
                self.failures
            ));
        }
        self.failures = 0;
        self.skip_noted = false;
    }

    /// A checkpoint returned an error: note it and return how long to wait.
    ///
    /// A latch skip is not a failure: nothing was attempted, and the latch
    /// printed its warning. It is noted once and keeps the normal interval.
    pub(super) fn failed(
        &mut self,
        e: &anyhow::Error,
        interval: Duration,
        backoff: fn(u32) -> Duration,
    ) -> Duration {
        if is_checkpoint_skip(e) {
            if !self.skip_noted {
                stderr_line(format_args!(
                    "Periodic checkpoints are skipped until a restart: {e}"
                ));
                self.skip_noted = true;
            }
            return interval;
        }
        self.failures += 1;
        // Say it once, then only occasionally: a busy database can refuse the
        // quiet moment for a while, and a warning per attempt would bury the
        // log without adding anything.
        if self.failures == 1 {
            stderr_line(format_args!("{}", first_failure_line(e)));
        } else if self.failures.is_multiple_of(10) {
            stderr_line(format_args!(
                "WARNING: {} checkpoints in a row have failed -- everything written since the last success would be lost to a hard kill: {e}",
                self.failures
            ));
        }
        backoff(self.failures)
    }
}

/// The warning for the first failure in a row. A failure that latches has
/// stopped checkpoints, so it must not promise a retry.
fn first_failure_line(e: &anyhow::Error) -> String {
    if latching_failure(&format!("{e:#}")).is_some() {
        format!(
            "WARNING: checkpoint failed, so recent writes stay in the log, and checkpoints are stopped (see the warning above): {e}"
        )
    } else {
        format!(
            "WARNING: checkpoint failed, so recent writes stay in the log until one succeeds. Retrying: {e}"
        )
    }
}

/// The final checkpoint was skipped because checkpoints are latched off:
/// every retry would be skipped the same way, so the error to return now.
/// `None` for any other error, which is retried.
pub(super) fn final_skip(e: &anyhow::Error) -> Option<anyhow::Error> {
    if !is_checkpoint_skip(e) {
        return None;
    }
    stderr_line(format_args!(
        "Final checkpoint skipped, because checkpoints are stopped: {e}"
    ));
    Some(anyhow::anyhow!("final checkpoint skipped: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const INTERVAL: Duration = Duration::from_secs(30);

    fn backoff(failures: u32) -> Duration {
        Duration::from_secs(100 + u64::from(failures))
    }

    fn skip() -> anyhow::Error {
        anyhow::anyhow!(
            "checkpoint skipped: an earlier one failed with a storage error and a retry would grow \
             ladybug.db and its shadow file; keep the WAL, free disk space if the disk is full, \
             and restart"
        )
    }

    /// A latch skip keeps the normal interval and is not counted, however
    /// many come in a row; a real failure is counted and backs off.
    #[test]
    fn a_skip_is_not_a_failure() {
        let mut notes = PeriodicNotes::default();
        for _ in 0..25 {
            assert_eq!(notes.failed(&skip(), INTERVAL, backoff), INTERVAL);
        }
        assert_eq!(notes.failures, 0);
        assert!(notes.skip_noted);

        let busy = anyhow::anyhow!("the database is busy");
        assert_eq!(notes.failed(&busy, INTERVAL, backoff), backoff(1));
        assert_eq!(notes.failures, 1);

        notes.succeeded();
        assert_eq!(notes.failures, 0);
        assert!(!notes.skip_noted);
    }

    /// A failure that stops checkpoints does not promise a retry; any other
    /// failure does.
    #[test]
    fn a_latching_failure_does_not_promise_a_retry() {
        for text in [
            "IO exception: No space left on device",
            "Storage exception: bad page",
            "Buffer manager exception: the buffer pool is full",
        ] {
            let line = first_failure_line(&anyhow::anyhow!("{text}"));
            assert!(!line.contains("Retrying"), "{line}");
            assert!(line.contains("checkpoints are stopped"), "{line}");
        }
        let wrapped = anyhow::anyhow!("IO exception: disk full").context("checkpoint");
        assert!(!first_failure_line(&wrapped).contains("Retrying"));
        let busy = first_failure_line(&anyhow::anyhow!("the database is busy"));
        assert!(busy.contains("Retrying"), "{busy}");
    }

    /// At shutdown a skip ends the wait at once; anything else is retried.
    #[test]
    fn a_final_skip_stops_the_retries() {
        let stop = final_skip(&skip()).expect("a skip stops the final checkpoint");
        assert!(
            stop.to_string().starts_with("final checkpoint skipped:"),
            "{stop}"
        );
        assert!(final_skip(&anyhow::anyhow!("the database is busy")).is_none());
    }
}
