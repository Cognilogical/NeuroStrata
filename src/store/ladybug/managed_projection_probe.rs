use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

#[derive(Default)]
struct Probe {
    count: AtomicUsize,
    order: Mutex<Vec<String>>,
}

static PROBES: OnceLock<Mutex<HashMap<String, Arc<Probe>>>> = OnceLock::new();

fn probe(namespace_key: &str) -> Arc<Probe> {
    let mut probes = PROBES
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .expect("managed projection probe map");
    Arc::clone(probes.entry(namespace_key.to_string()).or_default())
}

pub(crate) fn record(namespace_key: &str, graph_iri: &str) {
    let probe = probe(namespace_key);
    probe.count.fetch_add(1, Ordering::SeqCst);
    probe
        .order
        .lock()
        .expect("managed projection probe order")
        .push(graph_iri.to_string());
}

pub(crate) fn count_for_namespace(namespace: &str) -> usize {
    probe(&ontobug::ladybug::encode_namespace(namespace))
        .count
        .load(Ordering::SeqCst)
}

pub(crate) fn order_for_namespace(namespace: &str) -> Vec<String> {
    probe(&ontobug::ladybug::encode_namespace(namespace))
        .order
        .lock()
        .expect("managed projection probe order")
        .clone()
}

pub(crate) fn reset(namespace: &str) {
    let probe = probe(&ontobug::ladybug::encode_namespace(namespace));
    probe.count.store(0, Ordering::SeqCst);
    probe
        .order
        .lock()
        .expect("managed projection probe order")
        .clear();
}
