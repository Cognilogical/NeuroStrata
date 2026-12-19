//! Support shared by the whole crate's test build.
//!
//! `std::env` is process-global, so tests that mutate the same variable
//! must not run concurrently: one test's `remove_var` strands another's
//! `expect`. [`ENV_LOCK`] is the crate-wide lock that serializes the
//! env-mutating tests across module boundaries — the daemon tests
//! (`NEUROSTRATA_PROJECT_ROOT`) and the config tests (`TYPESAFE_API_KEY`).
//! It is re-exported here from [`crate::daemon`] (which owns the
//! project-root env contract) so every test module names the *same* lock
//! object — exactly one mutex per resource, never a parallel duplicate that
//! would fail to coordinate. A test mutating a variable no other test reads
//! does not race and needs no lock.
//!
//! The credential files are the second process-global resource:
//! `daemon.token` and `operator.token` under `~/.config/neurostrata` are
//! created by every spawned test daemon at startup and reread by its
//! shutdown path, while the server proxy tests rewrite and delete them.
//! Their shared lock is [`crate::daemon::CREDENTIAL_FILE_TEST_LOCK`], owned
//! by the daemon module that owns the files — see
//! [`crate::daemon::credential_file_test_lock`].

/// The crate-wide lock serializing the env-mutating tests that route through
/// it; held for each test's full body. Poisoning (a panic while holding it)
/// is tolerated — `.unwrap_or_else(|e| e.into_inner())`.
///
/// Re-exported from [`crate::daemon::ENV_LOCK`] so `crate::test_support` and
/// `crate::daemon` name the same object.
pub(crate) use crate::daemon::ENV_LOCK;

/// Acquire [`ENV_LOCK`] for an env-mutating test, recovering poison left by an
/// earlier panicking holder. Environment changes are restored by RAII guards
/// before unwind reaches this mutex, so a prior panic cannot leak a value and
/// must not cascade into later tests panicking on the poisoned lock.
pub(crate) fn env_test_lock() -> std::sync::MutexGuard<'static, ()> {
    ENV_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Holds [`ENV_LOCK`] while a request without a principal header runs as
/// `base`. Fields drop in order: the variables are restored, then the lock
/// is released.
pub(crate) struct BasePrincipal {
    _strict: crate::rebac::tests::EnvGuard,
    _principal: crate::rebac::tests::EnvGuard,
    _env: std::sync::MutexGuard<'static, ()>,
}

pub(crate) fn base_principal(base: &str) -> BasePrincipal {
    use crate::rebac::tests::EnvGuard;
    let env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    BasePrincipal {
        _strict: EnvGuard::unset("NEUROSTRATA_STRICT_REBAC"),
        _principal: EnvGuard::set("NEUROSTRATA_PRINCIPAL", base),
        _env: env,
    }
}
