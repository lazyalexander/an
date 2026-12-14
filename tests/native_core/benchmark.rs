//! Step 6 long-history read benchmark. Run in release mode:
//! cargo test --release --offline --test native_core long_history -- --ignored --nocapture
//!
//! A real task supplies one stamped submission, instruction and agent message.
//! Their stamps are reused when the history is extended to the target length,
//! so every projected event passes the same authority checks as recorded data.
//! Each measurement includes one `an` process start, which is how Studio and
//! the runner call these operations.
use super::*;
use std::time::Instant;

const NODES: usize = 32;
const SAMPLES: usize = 7;

fn seed() -> Fixture {
    let f = Fixture::graph_task();
    for i in 0..NODES {
        f.graph(
            "submit",
            json!({"base_revision":i,"idempotency_key":format!("n{i}"),"nodes":[Fixture::surface(&format!("s{i}"))]}),
        )
        .unwrap();
    }
    let revision = f.graph("state", json!({})).unwrap()["revision"].clone();
    f.graph("instruct", json!({"text":"seed","revision":revision}))
        .unwrap();
    f
}

/// Extend the recorded history to `events` entries by repeating the recorded
/// submission and instruction shapes with fresh cursors.
fn extend(f: &Fixture, events: usize, submissions: bool) {
    let mut graph = f.stored("graph", "task");
    let history = graph["events"].as_array().unwrap().clone();
    let template = |kind: &str| {
        history
            .iter()
            .rev()
            .find(|e| e["kind"] == kind)
            .unwrap_or_else(|| panic!("no recorded {kind} event"))
            .clone()
    };
    let instruction = template("instruction");
    let submitted = template("submitted");
    let mut list = history;
    while list.len() < events {
        let cursor = list.len() + 1;
        let mut event = if submissions && cursor.is_multiple_of(2) {
            submitted.clone()
        } else {
            instruction.clone()
        };
        event["cursor"] = json!(cursor);
        if event["kind"] == "instruction" {
            event["data"]["text"] = json!(format!("instruction {cursor}"));
        }
        list.push(event);
    }
    graph["events"] = json!(list);
    f.insert("graph", "task", graph);
}

fn time(f: &Fixture, action: &str, args: Value) -> (f64, f64) {
    let run = || {
        let start = Instant::now();
        let result = f.graph(action, args.clone());
        (start.elapsed().as_secs_f64() * 1000.0, result)
    };
    let (cold, first) = run();
    first.unwrap_or_else(|e| panic!("{action}: {e}"));
    let mut warm: Vec<f64> = (0..SAMPLES).map(|_| run().0).collect();
    warm.sort_by(|a, b| a.partial_cmp(b).unwrap());
    (cold, warm[SAMPLES / 2])
}

#[test]
#[ignore = "release long-history benchmark"]
fn long_history() {
    let baseline = seed();
    let (_, spawn) = time(&baseline, "wake-monitor", json!({}));
    println!("process baseline (wake-monitor on a fresh task): {spawn:.1} ms");
    println!("| workload | events | operation | cold ms | warm median ms |");
    println!("|---|---|---|---|---|");
    for submissions in [false, true] {
        for events in [1_000usize, 10_000] {
            let f = seed();
            extend(&f, events, submissions);
            let tip = events as u64;
            let workload = if submissions {
                "half submissions"
            } else {
                "instructions"
            };
            let revision = f.graph("state", json!({})).unwrap()["revision"].clone();
            let operations: Vec<(&str, &str, Value)> = vec![
                ("state", "state", json!({})),
                ("view", "view", json!({})),
                (
                    "wake-batch (one new event)",
                    "wake-batch",
                    json!({"after":tip-1,"limit":200}),
                ),
                ("wake-monitor", "wake-monitor", json!({})),
                ("summary", "summary", json!({})),
                (
                    "conversation (last 50)",
                    "conversation",
                    json!({"after":tip-50,"limit":50}),
                ),
            ];
            for (label, action, args) in operations {
                let (cold, warm) = time(&f, action, args);
                println!("| {workload} | {events} | {label} | {cold:.1} | {warm:.1} |");
            }
            let start = Instant::now();
            f.graph(
                "submit",
                json!({"base_revision":revision,"idempotency_key":"extra","nodes":[Fixture::surface("extra")]}),
            )
            .unwrap();
            println!(
                "| {workload} | {events} | submit one node | {:.1} | - |",
                start.elapsed().as_secs_f64() * 1000.0
            );
        }
    }
}
