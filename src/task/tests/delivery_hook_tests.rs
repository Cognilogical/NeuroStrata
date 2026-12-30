use super::*;

/// Hooks are scoped to the runtime that installed them: two tests running
/// at once on their own runtimes each see only their own hook.
#[test]
fn task_delivery_hooks_are_scoped_to_their_runtime() {
    use std::sync::{Arc, Barrier, Mutex as StdMutex};

    let barrier = Arc::new(Barrier::new(2));
    let workers: Vec<_> = ["first", "second"]
        .into_iter()
        .map(|label| {
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .build()
                    .expect("test runtime");
                runtime.block_on(async move {
                    let ran = Arc::new(StdMutex::new(Vec::new()));
                    let hook_ran = ran.clone();
                    let _hook = set_task_delivery_after_plan_hook(move || {
                        hook_ran.lock().unwrap().push(label);
                    });
                    // Both runtimes install before either takes: the old
                    // single-slot hook lost one of them here.
                    barrier.wait();
                    let hook = take_task_delivery_after_plan_hook().expect("this runtime's hook");
                    hook();
                    assert!(
                        take_task_delivery_after_plan_hook().is_none(),
                        "another runtime's hook must not be visible"
                    );
                    assert_eq!(*ran.lock().unwrap(), [label]);
                });
            })
        })
        .collect();
    for worker in workers {
        worker.join().expect("hook worker");
    }
}
