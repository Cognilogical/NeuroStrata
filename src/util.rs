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

/// The user's home folder. Call this, not `dirs::home_dir()`, so tests can
/// isolate it.
pub(crate) fn home_dir() -> Option<std::path::PathBuf> {
    // On Windows `dirs` asks the system and ignores the variables a test sets,
    // so a test would read the real home folder.
    #[cfg(all(test, windows))]
    if let Some(home) = std::env::var_os("USERPROFILE").filter(|home| !home.is_empty()) {
        return Some(std::path::PathBuf::from(home));
    }
    dirs::home_dir()
}

/// Write one line to stderr without panicking. `eprintln!` panics when the
/// write fails, and stderr is often a log file on the same volume as the store:
/// a warning about a full disk must not take the process down with it.
pub(crate) fn stderr_line(args: std::fmt::Arguments<'_>) {
    use std::io::Write;
    let _ = writeln!(std::io::stderr().lock(), "{args}");
}
/// Cut an open file to `len` bytes, also when it was opened only for appending.
#[cfg(not(windows))]
pub(crate) fn truncate_open_file(file: &std::fs::File, len: u64) -> std::io::Result<()> {
    file.set_len(len)
}

/// Cut an open file to `len` bytes, also when it was opened only for appending.
/// Windows refuses that through an append-only handle, so the same file is
/// reopened for writing.
#[cfg(windows)]
pub(crate) fn truncate_open_file(file: &std::fs::File, len: u64) -> std::io::Result<()> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle};
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const SHARE_READ_WRITE_DELETE: u32 = 0x7;
    // SAFETY: `file` keeps the handle open for the whole call.
    let reopened = unsafe {
        ReOpenFile(
            file.as_raw_handle(),
            GENERIC_WRITE,
            SHARE_READ_WRITE_DELETE,
            0,
        )
    };
    if reopened as isize == -1 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: the call succeeded, and nothing else owns the new handle.
    let writable = unsafe { std::fs::File::from_raw_handle(reopened) };
    writable.set_len(len)
}

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn ReOpenFile(
        original: *mut std::ffi::c_void,
        desired_access: u32,
        share_mode: u32,
        flags_and_attributes: u32,
    ) -> *mut std::ffi::c_void;
}

/// Whether a file-lock error is contention (someone else holds the lock)
/// rather than a real I/O failure. A permission error, a vanished directory or
/// a full disk must surface as itself: reporting it as "busy" sends the caller
/// to retry a condition retrying cannot fix. Windows reports a held lock as
/// error 33, which has no `WouldBlock` kind.
pub(crate) fn is_lock_contention(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::WouldBlock
        || error.raw_os_error() == fs2::lock_contended_error().raw_os_error()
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

    /// The mesh outbox undoes a failed append this way. The file stays append-only:
    /// the next write lands at the new end.
    #[test]
    fn an_append_only_file_can_be_cut_and_then_appended_to() {
        use std::io::Write as _;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("log.jsonl");
        std::fs::write(&path, b"kept\n").unwrap();
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        file.write_all(b"half a li").unwrap();
        truncate_open_file(&file, 5).expect("the file is cut back");
        file.write_all(b"next\n").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"kept\nnext\n");
    }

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
