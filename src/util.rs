//! Small shared primitives with no subsystem ownership.

use std::fmt;
use std::sync::{Mutex, MutexGuard};

/// A mutex was poisoned: the thread that held it panicked mid-mutation.
///
/// The guarded value may be half-updated, so adopting it would pretend a
/// failed mutation completed coherently. Callers either fail the operation
/// with this error (`Result` sites) or degrade the subsystem for that one
/// operation (the rest).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LockPoisoned;

impl fmt::Display for LockPoisoned {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("mutex lock is poisoned")
    }
}

impl std::error::Error for LockPoisoned {}

/// Acquires `m`, mapping poisoning to the typed [`LockPoisoned`] error.
///
/// This is the acquisition policy for the subsystems converted under #415
/// (blob store, recall metrics, ingest jobs, event bus): never panic, never
/// silently recover the guarded payload. Other shared-state locks in the
/// daemon still recover via `into_inner()` and are not covered by it yet.
pub fn lock_or_err<T>(m: &Mutex<T>) -> Result<MutexGuard<'_, T>, LockPoisoned> {
    m.lock().map_err(|_| LockPoisoned)
}

/// Collects the log lines written while a test runs, so a test can tell a
/// logged event from a silent one. Install [`CapturedLogs::warn_dispatch`]
/// with `tracing::dispatcher::with_default` or `set_default`, then read
/// [`CapturedLogs::text`].
#[cfg(test)]
#[derive(Clone, Default)]
pub(crate) struct CapturedLogs(std::sync::Arc<Mutex<Vec<u8>>>);

#[cfg(test)]
impl CapturedLogs {
    /// A subscriber that writes WARN and above, without colour codes, here.
    pub(crate) fn warn_dispatch(&self) -> tracing::Dispatch {
        tracing::Dispatch::new(
            tracing_subscriber::fmt()
                .with_writer(self.clone())
                .with_max_level(tracing::Level::WARN)
                .with_ansi(false)
                .finish(),
        )
    }

    pub(crate) fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap_or_else(|e| e.into_inner())).into_owned()
    }
}

#[cfg(test)]
impl std::io::Write for CapturedLogs {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CapturedLogs {
    type Writer = CapturedLogs;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helper_locks_a_healthy_mutex() {
        let mutex = Mutex::new(41);
        let mut guard = lock_or_err(&mutex).expect("a healthy mutex locks");
        *guard += 1;
        drop(guard);
        assert_eq!(*mutex.lock().expect("re-lock"), 42);
    }

    #[test]
    fn helper_maps_poison_to_error() {
        let mutex = Mutex::new(0);
        std::thread::scope(|scope| {
            let poisoner = scope.spawn(|| {
                let _guard = mutex.lock().expect("poison target lock");
                panic!("poison the mutex on purpose");
            });
            assert!(poisoner.join().is_err(), "the poisoner must unwind");
        });

        let error = lock_or_err(&mutex).expect_err("poison must map to LockPoisoned");
        assert!(
            error.to_string().contains("poisoned"),
            "the error message must name poisoning: {error}"
        );
        let _: &dyn std::error::Error = &error;
    }
}
