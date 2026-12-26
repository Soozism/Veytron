//! Performance probe for the acceptance budget report
//! (`docs/dev/acceptance-report.md`). Measures, in-process against a
//! real SQLite store with policy, journal and audit active:
//!
//! - local capability invocation latency (executor pipeline), and
//! - durable event publish latency.
//!
//! Run: `cargo run --release --example perf_probe -p veytron-cli`
#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::print_stdout,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss
)]

use std::sync::Arc;
use std::time::Instant;

use veytron_cli::automation::Automation;
use veytron_cli::events::NewEvent;
use veytron_core::{CapabilityId, Principal, PrincipalChain, TriggerSource};
use veytron_runtime::{CancellationToken, DenyApprover, ExecutionRequest};

fn percentile(sorted: &[f64], fraction: f64) -> f64 {
    let index = ((sorted.len() as f64) * fraction).ceil() as usize;
    sorted[index.saturating_sub(1).min(sorted.len() - 1)]
}

fn report(name: &str, mut samples_ms: Vec<f64>) {
    samples_ms.sort_by(f64::total_cmp);
    println!(
        "{name}: n={} p50={:.3}ms p95={:.3}ms max={:.3}ms",
        samples_ms.len(),
        percentile(&samples_ms, 0.50),
        percentile(&samples_ms, 0.95),
        samples_ms.last().copied().unwrap_or_default()
    );
}

#[tokio::main]
async fn main() {
    let dir = std::env::temp_dir().join(format!("veytron-perf-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).unwrap();
    let automation = Automation::open(&dir.join("veytron.db"), None, Arc::new(DenyApprover))
        .expect("automation opens");
    let executor = veytron_cli::app::make_executor(
        &automation.store(),
        None,
        None,
        Arc::new(DenyApprover),
        automation.snapshot().clone(),
        automation.policy().clone(),
    );
    let capability = CapabilityId::parse("text.trim.generate").unwrap();

    // Warm up, then measure the full pipeline: resolve, policy,
    // journal intent/outcome, audit chain append, builtin invoke.
    let mut invocation = Vec::new();
    for round in 0..220 {
        let request = ExecutionRequest::new(
            uuid::Uuid::now_v7().to_string(),
            uuid::Uuid::now_v7().to_string(),
            capability.clone(),
            serde_json::json!({"text": "  hello veytron  "}),
            Principal::user(),
            PrincipalChain::root(),
            TriggerSource::Manual,
        );
        let started = Instant::now();
        let result = executor
            .execute(
                automation.snapshot(),
                automation.policy(),
                request,
                CancellationToken::new(),
            )
            .await
            .expect("invocation succeeds");
        assert_eq!(result.output["text"], "hello veytron");
        if round >= 20 {
            invocation.push(started.elapsed().as_secs_f64() * 1000.0);
        }
    }
    report("capability_invocation", invocation);

    // Durable event publish (insert + offset bookkeeping, WAL/FULL).
    let store = automation.store();
    let mut publish = Vec::new();
    for seq in 1..=220_i64 {
        let event = NewEvent {
            event_id: uuid::Uuid::now_v7().to_string(),
            topic: "perf.probe.tick".into(),
            publisher_id: "veytron.perf-probe".into(),
            publisher_epoch: "probe".into(),
            publisher_seq: seq,
            occurred_at_ms: seq,
            correlation_id: None,
            payload: serde_json::json!({"seq": seq}),
        };
        let started = Instant::now();
        {
            let guard = store.lock().unwrap();
            guard.publish_event(&event).expect("publish succeeds");
        }
        if seq > 20 {
            publish.push(started.elapsed().as_secs_f64() * 1000.0);
        }
    }
    report("event_publish_durable", publish);
}
