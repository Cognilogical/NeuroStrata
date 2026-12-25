use super::*;
use crate::store::ladybug::tests::common::{seed_form_scan_fixture, SCAN_FORM_A, SCAN_FORM_B};
use std::sync::mpsc;
use std::time::Duration;

mod busy_reads;
mod busy_retry;
mod migration_budget;
mod write_deadline;

pub(in crate::store::ladybug::tests) async fn alias_count(store: &LadybugStore) -> i64 {
    store
        .with_conn(|conn| {
            let mut rows = conn.query("MATCH (a:LegacyIdAlias) RETURN count(a)")?;
            Ok(rows
                .next()
                .map(|row| row.row_result())
                .transpose()?
                .and_then(|row| match row.first() {
                    Some(lbug::Value::Int64(n)) => Some(*n),
                    _ => None,
                })
                .unwrap_or(-1))
        })
        .await
        .expect("alias count query")
}

pub(in crate::store::ladybug::tests) fn expected_busy_message(operation: &str) -> String {
    format!(
            "the database is busy: {operation} did not finish within 20ms. No statement was dispatched, so retrying is safe."
        )
}

pub(in crate::store::ladybug::tests) async fn wait_until(
    mut condition: impl FnMut() -> bool,
    limit: Duration,
) {
    let deadline = std::time::Instant::now() + limit;
    while !condition() {
        assert!(
            std::time::Instant::now() < deadline,
            "condition did not become true within {limit:?}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Runs `write_with_deadline` until its blocking statement has started,
/// then drops the caller future while the statement is still blocked.
pub(in crate::store::ladybug::tests) async fn cancel_after_dispatch(
    store: &LadybugStore,
    started: Arc<tokio::sync::Notify>,
    release_rx: Arc<std::sync::Mutex<mpsc::Receiver<()>>>,
) {
    let statement = {
        let started = Arc::clone(&started);
        move |_conn: &Connection| {
            started.notify_one();
            let _ = release_rx
                .lock()
                .expect("release channel lock")
                .recv_timeout(Duration::from_secs(5));
            Ok(())
        }
    };
    let mut write = Box::pin(store.write_with_deadline("writing a memory", statement));
    tokio::select! {
        result = &mut write => panic!("the write finished before it could be cancelled: {result:?}"),
        _ = started.notified() => {}
    }
    drop(write);
}
