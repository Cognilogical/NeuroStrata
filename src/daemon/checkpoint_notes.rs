//! What the daemon's checkpoint loops print about a checkpoint that did not
//! run: a failure, or a skip because checkpoints are latched off.

use crate::store::ladybug::checkpoint::is_checkpoint_skip;
use crate::util::stderr_line;
use std::time::Duration;

/// The periodic loop's running count of failures, and whether it has noted
/// that checkpoints are skipped.
#[derive(Default)]
pub(crate) struct PeriodicNotes {
    failures: u32,
    skip_noted: bool,
}

impl PeriodicNotes {
    /// A checkpoint succeeded: say so if earlier ones failed, and start over.
    pub(crate) fn succeeded(&mut self) {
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
    /// `skip_reason` is the message the next checkpoint's skip would give,
    /// when it will be skipped. `unflushed_note` is non-empty while a forced
    /// commit is known to be outside the WAL.
    ///
    /// A latch skip is not a failure: nothing was attempted, and the latch
    /// printed its warning. It is noted once and keeps the normal interval.
    pub(crate) fn failed(
        &mut self,
        e: &anyhow::Error,
        skip_reason: Option<&str>,
        unflushed_note: &str,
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
            stderr_line(format_args!(
                "{}",
                first_failure_line(e, skip_reason, unflushed_note)
            ));
        } else if self.failures.is_multiple_of(10) {
            stderr_line(format_args!(
                "WARNING: {} checkpoints in a row have failed -- everything written since the last success would be lost to a hard kill: {e}",
                self.failures
            ));
        }
        backoff(self.failures)
    }
}

/// The warning for the first failure in a row. When the next checkpoint will
/// be skipped, it must not promise a retry, and it passes on the skip's own
/// message: the recovery, and any changes a restart may lose. While a forced
/// commit is outside the WAL, the retry line does not say recent writes are
/// in the log, and carries that note instead.
fn first_failure_line(
    e: &anyhow::Error,
    skip_reason: Option<&str>,
    unflushed_note: &str,
) -> String {
    if let Some(reason) = skip_reason {
        format!("WARNING: checkpoint failed and checkpoints are stopped: {e}. {reason}")
    } else if !unflushed_note.is_empty() {
        format!("WARNING: checkpoint failed. Retrying: {e}.{unflushed_note}")
    } else {
        format!(
            "WARNING: checkpoint failed, so recent writes stay in the log until one succeeds. Retrying: {e}"
        )
    }
}

/// The final checkpoint failed and checkpoints are now stopped: a retry would
/// only be skipped, so the error to return now. `reason` is the message the
/// skip would give (the recovery, and any changes a restart may lose), and it
/// is passed on whole. `None` when a retry can run.
pub(crate) fn final_stopped(e: &anyhow::Error, reason: Option<&str>) -> Option<anyhow::Error> {
    let reason = reason?;
    stderr_line(format_args!(
        "ERROR: final checkpoint failed and checkpoints are stopped, so it is not retried: {e}. {reason}"
    ));
    Some(anyhow::anyhow!(
        "final checkpoint failed and stopped checkpoints: {e}. {reason}"
    ))
}

/// The final checkpoint was skipped because checkpoints are latched off:
/// every retry would be skipped the same way, so the error to return now.
/// `None` for any other error, which is retried.
pub(crate) fn final_skip(e: &anyhow::Error) -> Option<anyhow::Error> {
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
            assert_eq!(notes.failed(&skip(), None, "", INTERVAL, backoff), INTERVAL);
        }
        assert_eq!(notes.failures, 0);
        assert!(notes.skip_noted);

        let busy = anyhow::anyhow!("the database is busy");
        assert_eq!(notes.failed(&busy, None, "", INTERVAL, backoff), backoff(1));
        assert_eq!(notes.failures, 1);

        notes.succeeded();
        assert_eq!(notes.failures, 0);
        assert!(!notes.skip_noted);
    }

    /// A failure after which checkpoints are skipped does not promise a
    /// retry, whatever its text; any other failure does.
    #[test]
    fn a_failure_that_stops_checkpoints_does_not_promise_a_retry() {
        let io = anyhow::anyhow!("IO exception: No space left on device");
        let reason = "checkpoint skipped: free disk space and restart. A restart may lose them.";
        let stopped = first_failure_line(&io, Some(reason), "");
        assert!(!stopped.contains("Retrying"), "{stopped}");
        assert!(stopped.contains("checkpoints are stopped"), "{stopped}");
        assert!(
            stopped.contains(reason),
            "the skip's message is passed on: {stopped}"
        );
        assert!(!stopped.contains("stay in the log"), "{stopped}");
        // A probe that timed out: no latching text, but the latch stays set.
        let timeout = anyhow::anyhow!("timeout waiting for active transactions");
        assert!(!first_failure_line(&timeout, Some(reason), "").contains("Retrying"));
        // Latching text in a wrapped error that never reached the latch.
        let wrapped = io.context("opening a connection");
        let retry = first_failure_line(&wrapped, None, "");
        assert!(retry.contains("Retrying"), "{retry}");
        assert!(retry.contains("stay in the log"), "{retry}");
        // A retry while a forced commit is outside the WAL names that loss
        // and does not say recent writes are in the log.
        let note = " A COPY FROM committed outside the WAL; a restart may lose it.";
        let unsafe_retry = first_failure_line(&timeout, None, note);
        assert!(unsafe_retry.contains("Retrying"), "{unsafe_retry}");
        assert!(unsafe_retry.contains(note), "{unsafe_retry}");
        assert!(!unsafe_retry.contains("stay in the log"), "{unsafe_retry}");
    }

    /// At shutdown a failure that stopped checkpoints ends the wait at once.
    #[test]
    fn a_final_failure_that_stops_checkpoints_is_not_retried() {
        let e = anyhow::anyhow!("IO exception: disk full");
        let reason = "checkpoint skipped: free disk space and restart. A restart may lose them.";
        let stop = final_stopped(&e, Some(reason)).expect("a stopped failure is not retried");
        let text = stop.to_string();
        assert!(text.starts_with("final checkpoint failed"), "{text}");
        assert!(text.contains(reason), "the recovery is passed on: {text}");
        assert!(final_stopped(&e, None).is_none());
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
