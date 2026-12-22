use std::sync::{Condvar, Mutex, OnceLock};

struct State {
    armed: bool,
    arrived: bool,
    released: bool,
    namespace: String,
}

fn slot() -> &'static (Mutex<State>, Condvar) {
    static SLOT: OnceLock<(Mutex<State>, Condvar)> = OnceLock::new();
    SLOT.get_or_init(|| {
        (
            Mutex::new(State {
                armed: false,
                arrived: false,
                released: false,
                namespace: String::new(),
            }),
            Condvar::new(),
        )
    })
}

/// Arms the hook for `namespace` until dropped.
pub struct Guard;

impl Drop for Guard {
    fn drop(&mut self) {
        let (lock, ready) = slot();
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        state.armed = false;
        state.released = true;
        ready.notify_all();
    }
}

/// Arm the hook. Only one arm may be live at a time.
pub fn arm(namespace: &str) -> Guard {
    let (lock, _ready) = slot();
    let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
    state.armed = true;
    state.arrived = false;
    state.released = false;
    state.namespace = namespace.to_string();
    Guard
}

/// Called from `upsert`: pause before the writer turn when armed for this
/// namespace, until the guard is dropped.
pub fn pause_if_armed(namespace: &str) {
    let (lock, ready) = slot();
    let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
    if !state.armed || state.namespace != namespace {
        return;
    }
    state.arrived = true;
    ready.notify_all();
    while !state.released {
        state = ready.wait(state).unwrap_or_else(|e| e.into_inner());
    }
}

/// Block the test until the hooked upsert has reached the pause point.
///
/// Bounded so a hook regression surfaces as a test failure instead of a
/// hung binary; an RAII guard always releases the writer.
pub fn wait_until_arrived() {
    let (lock, ready) = slot();
    let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while !state.arrived {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        assert!(
            !remaining.is_zero(),
            "the alias race hook was never reached"
        );
        let (next, _timeout) = ready
            .wait_timeout(state, remaining)
            .unwrap_or_else(|e| e.into_inner());
        state = next;
    }
}
