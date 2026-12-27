#[cfg(test)]
use super::HashSet;
#[cfg(test)]
use super::PathBuf;
#[cfg(test)]
use super::Result;

#[cfg(test)]
pub(super) struct FormScanClock {
    pub(super) now: i64,
    pub(super) advance_after_edges_for: &'static str,
}

#[cfg(test)]
#[derive(Default)]
pub(super) struct FormScanCounts {
    pub(super) exact: std::sync::atomic::AtomicUsize,
    pub(super) directory: std::sync::atomic::AtomicUsize,
    pub(super) metadata: std::sync::atomic::AtomicUsize,
    pub(super) exact_failures: std::sync::Mutex<HashSet<String>>,
    pub(super) fail_shared_metadata: std::sync::atomic::AtomicBool,
    pub(super) clock: std::sync::Mutex<Option<FormScanClock>>,
}

#[cfg(test)]
impl FormScanCounts {
    pub(super) fn check_exact<'a>(&self, paths: impl IntoIterator<Item = &'a str>) -> Result<()> {
        let failures = self.exact_failures.lock().unwrap();
        if let Some(path) = paths.into_iter().find(|path| failures.contains(*path)) {
            anyhow::bail!("injected exact-file query failure for {path:?}");
        }
        Ok(())
    }

    pub(super) fn finish_edges(&self, path: &str) {
        if let Some(clock) = self.clock.lock().unwrap().as_mut() {
            if path == clock.advance_after_edges_for {
                clock.now += 1;
            }
        }
    }

    pub(super) fn metadata_now(&self) -> i64 {
        self.clock
            .lock()
            .unwrap()
            .as_ref()
            .map_or_else(|| chrono::Utc::now().timestamp(), |clock| clock.now)
    }

    pub(super) fn take(&self) -> (usize, usize, usize) {
        use std::sync::atomic::Ordering::Relaxed;
        (
            self.exact.swap(0, Relaxed),
            self.directory.swap(0, Relaxed),
            self.metadata.swap(0, Relaxed),
        )
    }
}

#[cfg(test)]
pub(super) struct TestCleanupDir(pub(super) PathBuf);

#[cfg(test)]
impl Drop for TestCleanupDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
