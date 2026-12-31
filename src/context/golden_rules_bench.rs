//! On-demand latency bench for the `golden_rules` trigger (plan Task 6,
//! design "Constraints"). Ignored by default; run it with
//! `cargo test --bin neurostrata-mcp golden_rules_latency_bench -- --ignored --nocapture`.
//!
//! It never opens the installed daemon's store: every workload runs on a
//! fixture built in a temp dir. Workloads 1-3 use a store shaped like the
//! real one (eight Golden Rules of realistic length, global and pinned, among
//! ordinary rows); workload 4 uses 500 synthetic pinned rules with long
//! qualified ids, long custom types and some large texts; workload 5 makes
//! sustained calls in one epoch on those rules to measure ledger growth. A
//! failed gate fails the bench, as does a failed timed or sustained trigger
//! call (a failed claim is only counted: two concurrent claims may meet
//! "database busy").
//! Each sample is the
//! whole MCP call through the daemon's dispatcher, from the request to the
//! serialized response; the fixture is restored outside the timed interval.
//! Workloads 1-3 discard 20 untimed warm-ups, workload 4 three warm-up
//! rounds per state; workload 5 takes no latency samples: it measures
//! ledger growth from each session's first call. Per-sample rows go to a
//! JSONL file whose path is printed with the summary.

use crate::context::delivered::{DeliveredLedger, EpochStart, SessionScope};
use crate::server::as_principal;
use crate::task::{golden_rule_entry, golden_rule_hook_key, golden_rule_meta_key};
use crate::traits::{Embedder, MemoryPayload, VectorStore};
use serde_json::{json, Value};
use std::io::Write as _;
use std::sync::Arc;
use std::time::Instant;

const PRINCIPAL: &str = "bench";
const WARMUP: usize = 20;
const TIMED: usize = 200;
/// Workload 4 rounds: each round is 10 calls plus a claim-only baseline
/// round, and a claim against 505 rules costs about 3 s, so 25 rounds per
/// state (200 trigger and 50 claim samples) after a 3-round warm-up keep the
/// whole bench near ten minutes.
const TIMED_W4: usize = 25;
const WARMUP_W4: usize = 3;
/// Workload 5: sequential calls per session in one epoch, more than it
/// takes to send every synthetic rule, so the ledger reaches its peak.
const SUSTAINED: usize = 600;
/// The ledger's per-scope request cap (`MAX_REQUESTS` in delivered.rs);
/// retention (an hour) outlasts the run, so only the cap drops records.
const MODEL_MAX_REQUESTS: usize = 4096;
const REAL_NS: &str = "BenchReal";
const SYNTH_NS: &str = "BenchSynth";

/// Realistic Golden Rule texts, about the length of today's rules.
const REAL_RULES: [&str; 8] = [
    "RULE: NEVER use docker. ALWAYS use podman and podman-compose for every container build, run and compose file, in scripts, CI and documentation alike; a docker command in a script is a bug even when it happens to work on a developer machine.",
    "RULE: Prefer strict JSON and JSON Schema over YAML, TOML or their derivatives for every configuration, manifest and data file the project owns. A new YAML file needs an owner decision recorded as a memory first.",
    "RULE: ALWAYS use non-interactive flags (cp -f, rm -rf, apt-get -y) so the agent never hangs on a confirmation prompt; a command that can prompt must be given the flag that answers it.",
    "RULE: NEVER name NeuroStrata files, features, plans, specs, tasks, symbols or documentation after competitor companies, products or projects. Adopting a capability from a product comparison uses NeuroStrata-native domain terms only.",
    "RULE: Golden Rules arrive whole and are never cut or replaced by a pointer. Size is controlled where a rule is saved, not where it is shown; a surface that cannot fit a rule leaves it out and names it so the agent can read it whole.",
    "Project Rule: no HTTP routes for new agent-facing features. Extend an existing MCP tool (a new trigger or argument) and document every changed argument and reply field in docs/features-api/mcp-and-http-api.md, which the doc gate checks.",
    "Project Rule: build and test only through the locked build script on the build box, never a bare cargo invocation on the workstation, and never run the staged-quality script by hand; one full test run last, with no code change after it starts.",
    "Project Rule: never open, copy from or touch the live daemon's database while it runs. Probes and benchmarks use a copy or a fixture in a temp dir, and the daemon's data dir is never a test input.",
];

fn real_rule_id(i: usize) -> String {
    if i.is_multiple_of(2) {
        format!("8f3c2a{i:02}-5b1e-4d7a-9c0f-1e2d3c4b5a6f")
    } else {
        format!("NeuroStrata:rule:golden-rules-arrive-whole-and-in-time-{i:02}")
    }
}

async fn upsert(
    store: &Arc<dyn VectorStore>,
    ns: &str,
    id: &str,
    kind: &str,
    content: &str,
    metadata: Value,
) {
    let payload = MemoryPayload {
        content: content.to_string(),
        user_id: "owner".to_string(),
        memory_type: kind.to_string(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata,
    };
    store
        .upsert(ns, id, vec![0.5f32; 4], payload)
        .await
        .expect("seed row");
}

async fn open_store() -> (tempfile::TempDir, Arc<dyn VectorStore>) {
    // The daemon's default pool (384 MiB), not the 64 MiB test default:
    // workload 4 writes thousands of tasks. Run this bench alone, since the
    // variables are process-wide.
    std::env::set_var(
        "NEUROSTRATA_TEST_BUFFER_POOL_SIZE",
        (384u64 << 20).to_string(),
    );
    std::env::set_var("NEUROSTRATA_TEST_MAX_DB_SIZE", (8u64 << 30).to_string());
    let tmp = tempfile::tempdir().expect("tempdir");
    let store: Arc<dyn VectorStore> =
        Arc::new(crate::store::LadybugStore::for_testing(tmp.path().join("db"), 4).expect("open"));
    for ns in ["global", REAL_NS, SYNTH_NS] {
        store.init(ns).await.expect("init");
    }
    (tmp, store)
}

/// Five global rules and three pinned project rules (one with a custom
/// type), among 150 ordinary global rows and 400 ordinary project rows.
async fn seed_real(store: &Arc<dyn VectorStore>) {
    for (i, text) in REAL_RULES.iter().enumerate() {
        let id = real_rule_id(i);
        if i < 5 {
            upsert(store, "global", &id, "rule", text, json!({})).await;
        } else {
            let kind = if i == 7 {
                "operational_constraint"
            } else {
                "rule"
            };
            upsert(store, REAL_NS, &id, kind, text, json!({"pinned": true})).await;
        }
    }
    for i in 0..150 {
        let text = format!("Global fact {i}: the daemon keeps one delivered ledger per principal and session; facts like this one are listed but are not Golden Rules.");
        upsert(
            store,
            "global",
            &format!("global-fact-{i:04}"),
            "fact",
            &text,
            json!({}),
        )
        .await;
    }
    for i in 0..400 {
        let text = format!("Project fact {i}: src/context/golden_rules.rs reads the global rules and the pinned rows; this row is ordinary and unpinned.");
        upsert(
            store,
            REAL_NS,
            &format!("real-fact-{i:04}"),
            "fact",
            &text,
            json!({}),
        )
        .await;
    }
}

/// 500 pinned rules: ids of about 120 bytes, custom types of about 56 bytes,
/// texts of 200-600 bytes with every tenth one 3,000-6,000 bytes.
async fn seed_synth(store: &Arc<dyn VectorStore>) {
    for i in 0..500 {
        let id = format!(
            "BenchSynth:project:rule:qualified-identifier-of-realistic-pathological-length:{i:04}:{}",
            "q".repeat(40)
        );
        let kind = format!(
            "architectural_constraint_custom_type_with_a_long_name_{:02}",
            i % 17
        );
        let len = if i % 10 == 9 {
            3000 + (i * 37) % 3000
        } else {
            200 + (i * 53) % 400
        };
        let head = format!("RULE {i}: synthetic Golden Rule for the latency bench. ");
        let text = format!(
            "{head}{}",
            "lorem ipsum dolor sit amet ".repeat(len / 27 + 1)
        )
        .chars()
        .take(len)
        .collect::<String>();
        upsert(store, SYNTH_NS, &id, &kind, &text, json!({"pinned": true})).await;
    }
}

/// Each rule's keys in rank order: what "held" means for the trigger and for
/// a claim.
async fn ranked_keys(store: &Arc<dyn VectorStore>, ns: &str) -> Vec<[String; 2]> {
    crate::task::try_collect_golden_rules_shown(store, ns, crate::task::GoldenReader::Public)
        .await
        .expect("collect")
        .iter()
        .map(|r| {
            let entry = golden_rule_entry(r, false);
            [golden_rule_hook_key(&entry), golden_rule_meta_key(&entry)]
        })
        .collect()
}

fn scope(ns: &str, session: &str) -> SessionScope {
    as_principal(PRINCIPAL, || SessionScope::new(ns, session, None))
}

/// A new epoch for `session` holding the first `held` rules.
fn restore(ledger: &DeliveredLedger, ns: &str, session: &str, keys: &[[String; 2]], held: usize) {
    let s = scope(ns, session);
    ledger.begin_session_epoch(&s, EpochStart::Compact);
    if held > 0 {
        ledger.mark_delivered(&s, &keys[..held].concat());
    }
}

/// A 128-byte printable request id.
fn long_id(tag: &str, n: usize) -> String {
    let head = format!("{tag}-{n}-");
    format!("{head}{}", "r".repeat(128 - head.len()))
}

struct Dispatch {
    store: Arc<dyn VectorStore>,
    ledger: DeliveredLedger,
    emb: Arc<dyn Embedder>,
}

/// One result of one timed call.
#[derive(Clone)]
struct Sample {
    ms: f64,
    ok: bool,
    bytes: usize,
    shown: usize,
    not_shown: usize,
    /// Ids of the rules a trigger reply showed.
    ids: Vec<String>,
    /// The error a failed call returned, cut to 160 characters for the log.
    error: Option<String>,
    /// A short reply whole, for the log.
    small: Option<String>,
}

impl Dispatch {
    /// The whole MCP call, request to serialized response.
    async fn call(&self, name: &str, arguments: Value) -> Sample {
        let request: crate::server::JsonRpcRequest = serde_json::from_value(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {"name": name, "arguments": arguments},
        }))
        .expect("request");
        let start = Instant::now();
        let response = crate::server::process_mcp_request_with_watch_and_principal(
            request,
            self.emb.clone(),
            self.store.clone(),
            Arc::new(crate::ingest_jobs::IngestJobs::new()),
            None,
            Arc::new(crate::events::ThalamicBus::new(16)),
            None,
            self.ledger.clone(),
            PRINCIPAL.to_string(),
        )
        .await;
        let wire = serde_json::to_string(&response).expect("serialize");
        let ms = start.elapsed().as_secs_f64() * 1000.0;
        let inner: Value = response["result"]["content"][0]["text"]
            .as_str()
            .and_then(|t| serde_json::from_str(t).ok())
            .unwrap_or(Value::Null);
        let count = |field: &str| inner[field].as_array().map_or(0, Vec::len);
        let ok = if name == "neurostrata_context_plan" {
            inner["ok"] == json!(true)
        } else {
            // A claim that failed answers plain text ("ERROR: ..."), not JSON.
            response.get("error").is_none()
                && response["result"]["isError"] != json!(true)
                && inner.is_object()
                && inner.get("error").is_none()
        };
        let shown = if name == "neurostrata_context_plan" {
            count("golden_rules")
        } else {
            inner["auto_retrieved_context"]["golden_rules"]
                .as_array()
                .map_or(0, Vec::len)
        };
        let ids = inner["golden_rules"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|r| r["id"].as_str().map(str::to_string))
            .collect();
        Sample {
            ms,
            ok,
            bytes: wire.len(),
            shown,
            not_shown: count("not_shown"),
            ids,
            small: (wire.len() < 400).then(|| wire.clone()),
            error: (!ok).then(|| {
                let e = inner
                    .get("error")
                    .or_else(|| response.get("error"))
                    .map(|e| e.to_string())
                    .unwrap_or_else(|| {
                        response["result"]["content"][0]["text"]
                            .as_str()
                            .unwrap_or(&wire)
                            .to_string()
                    });
                e.chars().take(160).collect()
            }),
        }
    }
}

#[derive(Default)]
struct Series {
    samples: Vec<Sample>,
}

impl Series {
    fn pct(&self, p: f64) -> f64 {
        let mut ms: Vec<f64> = self.samples.iter().map(|s| s.ms).collect();
        if ms.is_empty() {
            return f64::NAN;
        }
        ms.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let rank = ((p / 100.0) * ms.len() as f64).ceil() as usize;
        ms[rank.clamp(1, ms.len()) - 1]
    }
    fn failures(&self) -> usize {
        self.samples.iter().filter(|s| !s.ok).count()
    }
    fn max_bytes(&self) -> usize {
        self.samples.iter().map(|s| s.bytes).max().unwrap_or(0)
    }
    fn line(&self, label: &str) -> String {
        let n = self.samples.len().max(1);
        let mean_bytes = self.samples.iter().map(|s| s.bytes).sum::<usize>() / n;
        let shown = self.samples.iter().map(|s| s.shown).sum::<usize>() as f64 / n as f64;
        let deferred = self.samples.iter().map(|s| s.not_shown).sum::<usize>() as f64 / n as f64;
        let mut errors: std::collections::BTreeMap<&str, usize> = Default::default();
        for e in self.samples.iter().filter_map(|s| s.error.as_deref()) {
            *errors.entry(e).or_default() += 1;
        }
        let line = format!(
            "{label:<44} n={:<5} p50={:>8.2}ms p95={:>8.2}ms fail={} bytes(mean/max)={}/{} shown={:.1} not_shown={:.1}",
            self.samples.len(),
            self.pct(50.0),
            self.pct(95.0),
            self.failures(),
            mean_bytes,
            self.max_bytes(),
            shown,
            deferred
        );
        if errors.is_empty() {
            line
        } else {
            format!("{line} errors={errors:?}")
        }
    }
}

struct Log {
    file: std::fs::File,
}

impl Log {
    fn row(
        &mut self,
        workload: &str,
        state: &str,
        kind: &str,
        caller: usize,
        requests_before: usize,
        s: &Sample,
    ) {
        writeln!(
            self.file,
            "{}",
            json!({
                "workload": workload, "state": state, "kind": kind, "caller": caller,
                "requests_before": requests_before, "ms": s.ms, "ok": s.ok,
                "bytes": s.bytes, "rules_selected": s.shown, "not_shown": s.not_shown, "error": s.error, "small_reply": s.small,
            })
        )
        .expect("write a sample row to the bench log");
    }
}

/// Retained-ledger estimate for one scope from what the bench recorded:
/// each request keeps its id and a copy of its keys; each delivered key
/// keeps its text and the ids of the requests that recorded it. Overheads
/// are generous (64 bytes per map entry, 24 per `String` header).
#[derive(Default, Clone)]
struct LedgerModel {
    requests: std::collections::VecDeque<(usize, Vec<String>)>,
    keys: std::collections::HashMap<String, usize>,
}

impl LedgerModel {
    fn record(&mut self, request_len: usize, keys: &[String]) {
        self.requests.push_back((request_len, keys.to_vec()));
        for k in keys {
            *self.keys.entry(k.clone()).or_default() += request_len;
        }
        // The cap evicts the oldest request and its holds.
        while self.requests.len() > MODEL_MAX_REQUESTS {
            let Some((len, old)) = self.requests.pop_front() else {
                break;
            };
            for k in old {
                if let Some(held) = self.keys.get_mut(&k) {
                    *held = held.saturating_sub(len);
                    if *held == 0 {
                        self.keys.remove(&k);
                    }
                }
            }
        }
    }
    fn bytes(&self) -> usize {
        let reqs: usize = self
            .requests
            .iter()
            .map(|(id, keys)| 64 + 24 + id + keys.iter().map(|k| 24 + k.len()).sum::<usize>())
            .sum();
        let keys: usize = self
            .keys
            .iter()
            .map(|(k, holders)| 64 + 24 + k.len() + 64 + holders)
            .sum();
        reqs + keys
    }
}

fn recorded_keys(entries: &[Value], ids: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for e in entries {
        if ids.iter().any(|id| e["id"].as_str() == Some(id.as_str())) {
            out.push(golden_rule_hook_key(e));
            out.push(golden_rule_meta_key(e));
            out.push(crate::context::delivered::delivery_key(
                e["id"].as_str().unwrap_or_default(),
                e["snippet"].as_str().unwrap_or_default(),
            ));
        }
    }
    out
}

fn trigger_args(ns: &str, session: &str, extra: Value) -> Value {
    let mut args = json!({
        "trigger": "golden_rules", "namespace": ns, "session_id": session, "reports_resets": true
    });
    for (k, v) in extra.as_object().expect("object") {
        args[k] = v.clone();
    }
    args
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "latency bench, run on demand (plan Task 6)"]
async fn golden_rules_latency_bench() {
    // Prints the store error behind a "Golden Rules could not be read" reply.
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::WARN)
        .with_test_writer()
        .try_init();
    let (_tmp, store) = open_store().await;
    seed_real(&store).await;
    seed_synth(&store).await;
    let d = Arc::new(Dispatch {
        store: store.clone(),
        ledger: DeliveredLedger::default(),
        emb: Arc::new(crate::guard::testkit::StubEmbedder),
    });
    let log_path = std::env::temp_dir().join("golden_rules_bench.jsonl");
    let mut log = Log {
        file: std::fs::File::create(&log_path).expect("log file"),
    };
    let mut report: Vec<String> = Vec::new();
    let mut trigger_p95_max: f64 = 0.0;
    let mut failures_total = 0usize;
    let mut trigger_failures = 0usize;

    let real_keys = ranked_keys(&store, REAL_NS).await;
    let synth_keys = ranked_keys(&store, SYNTH_NS).await;
    say(
        &mut report,
        format!(
            "fixture: {} real-shaped Golden Rules, {} synthetic",
            real_keys.len(),
            synth_keys.len()
        ),
    );
    let states = |n: usize| [("fresh", 0usize), ("half", n / 2), ("all", n)];

    // Workloads 1 and 2: the real-shaped store, 1 and 8 callers.
    for (workload, callers) in [("w1", 1usize), ("w2", 8usize)] {
        for (state, held) in states(real_keys.len()) {
            let mut series = Series::default();
            for i in 0..WARMUP + TIMED {
                let sessions: Vec<String> =
                    (0..callers).map(|c| format!("{workload}-s{c}")).collect();
                for s in &sessions {
                    restore(&d.ledger, REAL_NS, s, &real_keys, held);
                }
                let barrier = Arc::new(tokio::sync::Barrier::new(callers));
                let handles: Vec<_> = sessions
                    .iter()
                    .enumerate()
                    .map(|(c, s)| {
                        let (d, b) = (d.clone(), barrier.clone());
                        let args = trigger_args(
                            REAL_NS,
                            s,
                            json!({"request_id": long_id(workload, i * 8 + c)}),
                        );
                        tokio::spawn(crate::store::ladybug::as_current_caller(async move {
                            b.wait().await;
                            d.call("neurostrata_context_plan", args).await
                        }))
                    })
                    .collect();
                for (c, h) in handles.into_iter().enumerate() {
                    let s = h.await.expect("join");
                    if i >= WARMUP {
                        log.row(workload, state, "trigger", c, 0, &s);
                        series.samples.push(s);
                    }
                }
            }
            trigger_p95_max = trigger_p95_max.max(series.pct(95.0));
            failures_total += series.failures();
            trigger_failures += series.failures();
            say(
                &mut report,
                series.line(&format!("{workload} trigger {state} ({callers} callers)")),
            );
        }
    }

    // Workload 3: one scope with 4,096 requests; 64-entry give-back arrays.
    {
        let s = scope(REAL_NS, "w3-s0");
        let prefill_keys =
            |n: usize| vec![format!("prefill-key-a-{n}"), format!("prefill-key-b-{n}")];
        let mut series = Series::default();
        for i in 0..WARMUP + TIMED {
            d.ledger.begin_session_epoch(&s, EpochStart::Compact);
            for n in 0..4096 {
                let _ =
                    d.ledger
                        .record(&s, None, Some(&long_id("w3p", n)), false, &prefill_keys(n));
            }
            let forget: Vec<String> = (0..64)
                .map(|n| long_id("w3p", (i * 64 + n) % 4096))
                .collect();
            let settled: Vec<String> = (0..64)
                .map(|n| long_id("w3p", (i * 64 + 2048 + n) % 4096))
                .collect();
            let args = trigger_args(
                REAL_NS,
                "w3-s0",
                json!({"request_id": long_id("w3", i), "forget_request": forget, "settled": settled}),
            );
            let sample = d.call("neurostrata_context_plan", args).await;
            if i >= WARMUP {
                log.row("w3", "fresh", "trigger", 0, 4096, &sample);
                series.samples.push(sample);
            }
        }
        trigger_p95_max = trigger_p95_max.max(series.pct(95.0));
        failures_total += series.failures();
        trigger_failures += series.failures();
        say(
            &mut report,
            series.line("w3 trigger 4096 requests, 64+64 give-backs"),
        );
    }

    // Workload 4: 500 synthetic rules; 64 other scopes of 1,000 requests;
    // 8 trigger callers and 2 claim callers started together, against a
    // claim-only baseline interleaved round by round.
    for o in 0..64 {
        let s = scope(SYNTH_NS, &format!("w4-other-{o}"));
        d.ledger.begin_session_epoch(&s, EpochStart::Startup);
        for n in 0..1000 {
            let id = long_id(&format!("w4o{o}"), n);
            let _ = d
                .ledger
                .record(&s, None, Some(&id), false, &[format!("other-{o}-{n}")]);
        }
    }
    let created = crate::task::task_create_with_delivery(
        json!({"namespace": SYNTH_NS, "title": "bench claim template"}),
        d.emb.clone(),
        store.clone(),
        &d.ledger,
    )
    .await;
    let created: Value = serde_json::from_str(&created).expect("create reply");
    let template_id = created["id"].as_str().expect("task id").to_string();
    let (template_vec, template) = store
        .get(SYNTH_NS, &template_id)
        .await
        .expect("read template")
        .expect("template row");
    let synth_entries: Vec<Value> = crate::task::try_collect_golden_rules_shown(
        &store,
        SYNTH_NS,
        crate::task::GoldenReader::Public,
    )
    .await
    .expect("collect")
    .iter()
    .map(|r| golden_rule_entry(r, false))
    .collect();
    let mut claim_ratio_max: f64 = 0.0;
    let mut ledger_peak: usize = 0;
    // The two ends: nothing held (most rules sent, largest ledger) and every
    // rule held back by max_bytes (slowest trigger in earlier runs). Partly
    // held states measured between them (24 and 27 Dec runs).
    let variants: [(&str, usize, Option<u64>); 2] =
        [("held0", 0, None), ("all-deferred", 0, Some(1))];
    for (state, held, max_bytes) in variants {
        let mut trig = Series::default();
        let mut claim_mixed = Series::default();
        let mut claim_base = Series::default();
        let mut models: Vec<LedgerModel> = vec![LedgerModel::default(); 8];
        let mut prev: Vec<Option<String>> = vec![None; 8];
        for i in 0..WARMUP_W4 + TIMED_W4 {
            for with_trigger in [false, true] {
                // Two open tasks per round: the same two rows rewritten from a
                // template outside the timed interval, so the store does not
                // grow round by round (a create costs seconds here, and thousands
                // of new rows filled the buffer pool).
                let mut task_ids = Vec::new();
                for c in 0..2 {
                    let id = format!("{template_id}-claim-{c}");
                    let mut payload = template.clone();
                    let meta = payload.metadata.to_string().replace(&template_id, &id);
                    payload.metadata = serde_json::from_str(&meta).expect("task metadata");
                    store
                        .upsert(SYNTH_NS, &id, template_vec.clone(), payload)
                        .await
                        .expect("task row");
                    task_ids.push(id);
                }
                let trigger_sessions: Vec<String> = (0..8).map(|c| format!("w4-s{c}")).collect();
                // Claim A shares trigger caller 0's session; claim B has its own.
                let claim_sessions = ["w4-s0".to_string(), "w4-claim-b".to_string()];
                for s in trigger_sessions.iter().chain(claim_sessions.iter()) {
                    restore(&d.ledger, SYNTH_NS, s, &synth_keys, held);
                }
                if with_trigger {
                    // The epoch reset drops every record; the model follows.
                    models.iter_mut().for_each(|m| *m = LedgerModel::default());
                }
                let callers = if with_trigger { 10 } else { 2 };
                let barrier = Arc::new(tokio::sync::Barrier::new(callers));
                let mut handles = Vec::new();
                for (c, s) in claim_sessions.iter().enumerate() {
                    let (dd, b) = (d.clone(), barrier.clone());
                    let args = json!({"namespace": SYNTH_NS, "id": task_ids[c], "assignee": format!("bench-claim-{c}"), "session_id": s});
                    handles.push(tokio::spawn(crate::store::ladybug::as_current_caller(
                        async move {
                            b.wait().await;
                            (
                                "claim",
                                c,
                                dd.call("neurostrata_task_claim", args).await,
                                String::new(),
                            )
                        },
                    )));
                }
                if with_trigger {
                    for (c, s) in trigger_sessions.iter().enumerate() {
                        let (dd, b) = (d.clone(), barrier.clone());
                        let request = long_id("w4t", (i * 8 + c) * 4 + held % 4);
                        let mut extra = json!({"request_id": request, "pending": true});
                        if let Some(prior) = &prev[c] {
                            extra["settled"] = json!([prior]);
                        }
                        if let Some(m) = max_bytes {
                            extra["max_bytes"] = json!(m);
                        }
                        prev[c] = Some(request.clone());
                        let args = trigger_args(SYNTH_NS, s, extra);
                        handles.push(tokio::spawn(crate::store::ladybug::as_current_caller(
                            async move {
                                b.wait().await;
                                (
                                    "trigger",
                                    c,
                                    dd.call("neurostrata_context_plan", args).await,
                                    request,
                                )
                            },
                        )));
                    }
                }
                for h in handles {
                    let (kind, c, sample, request) = h.await.expect("join");
                    if kind == "trigger" && sample.shown > 0 {
                        models[c]
                            .record(request.len(), &recorded_keys(&synth_entries, &sample.ids));
                    }
                    if i < WARMUP_W4 {
                        continue;
                    }
                    let label = if with_trigger { "mixed" } else { "baseline" };
                    log.row("w4", &format!("{state}/{label}"), kind, c, 0, &sample);
                    match (kind, with_trigger) {
                        ("trigger", _) => trig.samples.push(sample),
                        ("claim", true) => claim_mixed.samples.push(sample),
                        _ => claim_base.samples.push(sample),
                    }
                }
                if with_trigger {
                    let peak = models.iter().map(LedgerModel::bytes).max().unwrap_or(0);
                    ledger_peak = ledger_peak.max(peak);
                }
            }
        }
        trigger_p95_max = trigger_p95_max.max(trig.pct(95.0));
        failures_total += trig.failures() + claim_mixed.failures() + claim_base.failures();
        trigger_failures += trig.failures();
        let ratio = claim_mixed.pct(95.0) / claim_base.pct(95.0);
        claim_ratio_max = claim_ratio_max.max(ratio);
        say(
            &mut report,
            trig.line(&format!("w4 trigger {state} (8 trigger + 2 claim)")),
        );
        say(
            &mut report,
            claim_mixed.line(&format!("w4 claim {state} with trigger callers")),
        );
        say(
            &mut report,
            claim_base.line(&format!("w4 claim {state} baseline (claim only)")),
        );
        say(
            &mut report,
            format!("w4 {state}: claim p95 ratio mixed/baseline = {ratio:.3}"),
        );
    }

    // Workload 5: ledger growth over sustained requests. Each of 8 sessions
    // makes SUSTAINED sequential pending calls in one epoch, each settling
    // the one before as a plugin does, with no reset, until it holds every
    // synthetic rule; the model follows each record.
    let sustained: Vec<_> = (0..8)
        .map(|c| {
            let (d, entries) = (d.clone(), synth_entries.clone());
            tokio::spawn(crate::store::ladybug::as_current_caller(async move {
                let session = format!("w5-s{c}");
                d.ledger
                    .begin_session_epoch(&scope(SYNTH_NS, &session), EpochStart::Startup);
                let (mut model, mut peak, mut failures) = (LedgerModel::default(), 0usize, 0usize);
                let mut prior: Option<String> = None;
                for i in 0..SUSTAINED {
                    let request = long_id(&format!("w5s{c}"), i);
                    let mut extra = json!({"request_id": request, "pending": true});
                    if let Some(p) = &prior {
                        extra["settled"] = json!([p]);
                    }
                    let args = trigger_args(SYNTH_NS, &session, extra);
                    let sample = d.call("neurostrata_context_plan", args).await;
                    failures += usize::from(!sample.ok);
                    if sample.shown > 0 {
                        model.record(request.len(), &recorded_keys(&entries, &sample.ids));
                    }
                    peak = peak.max(model.bytes());
                    prior = Some(request);
                }
                (peak, model.keys.len(), failures)
            }))
        })
        .collect();
    // Every synthetic rule's keys: what a session holds once all are sent.
    let all_ids: Vec<String> = synth_entries
        .iter()
        .filter_map(|e| e.get("id").and_then(Value::as_str).map(str::to_string))
        .collect();
    let expected_keys = recorded_keys(&synth_entries, &all_ids).len();
    let mut sustained_keys = 0usize;
    for h in sustained {
        let (peak, keys, failures) = h.await.expect("join");
        // A failed or short workload would measure an empty ledger.
        assert_eq!(failures, 0, "a sustained trigger call failed");
        assert_eq!(keys, expected_keys, "a sustained session missed rules");
        ledger_peak = ledger_peak.max(peak);
        sustained_keys = sustained_keys.max(keys);
        failures_total += failures;
    }
    say(
        &mut report,
        format!(
            "retained ledger per trigger session (estimate, peak over w4 rounds and \
             {SUSTAINED} sustained calls in one epoch, {sustained_keys} keys held): \
             {ledger_peak} bytes"
        ),
    );
    say(
        &mut report,
        format!(
            "GATE trigger p95 <= 250 ms everywhere: max p95 {trigger_p95_max:.2} ms -> {}",
            if trigger_p95_max <= 250.0 {
                "PASS"
            } else {
                "FAIL"
            }
        ),
    );
    say(
        &mut report,
        format!(
            "GATE claim p95 (w4) <= 1.2 x baseline: max ratio {claim_ratio_max:.3} -> {}",
            if claim_ratio_max <= 1.2 {
                "PASS"
            } else {
                "FAIL"
            }
        ),
    );
    say(
        &mut report,
        format!(
            "GATE ledger growth per session < 1 MiB: {ledger_peak} bytes -> {}",
            if ledger_peak < 1 << 20 {
                "PASS"
            } else {
                "FAIL"
            }
        ),
    );
    say(
        &mut report,
        format!("failed samples: {failures_total} ({trigger_failures} trigger)"),
    );
    say(
        &mut report,
        format!("per-sample log: {}", log_path.display()),
    );
    println!("\n=== golden_rules latency bench ===");
    for line in &report {
        println!("{line}");
    }
    // A failed gate fails the bench.
    assert!(trigger_p95_max <= 250.0, "trigger p95 gate failed");
    assert!(claim_ratio_max <= 1.2, "claim p95 ratio gate failed");
    assert!(ledger_peak < 1 << 20, "ledger growth gate failed");
    // A failed trigger reply is fast and would pass the latency gate.
    assert_eq!(trigger_failures, 0, "a timed trigger call failed");
}

/// Keep a report line and print it at once, so a later failure keeps it.
fn say(report: &mut Vec<String>, line: String) {
    println!("[bench {}] {line}", chrono::Utc::now().format("%H:%M:%S"));
    report.push(line);
}
