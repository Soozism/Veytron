//! Durable events and activity-session store tests.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use veytron_cli::activity::{SessionEnded, SessionTracker};
use veytron_cli::events::{NackOutcome, NewEvent, PublishOutcome};
use veytron_cli::store::{Store, StoreError};

fn event(seq: i64) -> NewEvent {
    NewEvent {
        event_id: format!("event-{seq}"),
        topic: "activity.session.ended".to_owned(),
        publisher_id: "activity-tracker".to_owned(),
        publisher_epoch: "epoch-1".to_owned(),
        publisher_seq: seq,
        occurred_at_ms: 1_000 + seq,
        correlation_id: None,
        payload: serde_json::json!({"app": "editor", "duration_ms": 1000}),
    }
}

fn temp_db(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "veytron-events-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("veytron.db")
}

#[test]
fn durable_redelivery_until_ack_across_reopen() {
    let path = temp_db("redelivery");
    {
        let store = Store::open(&path).unwrap();
        for seq in 1..=3 {
            assert_eq!(
                store.publish_event(&event(seq)).unwrap(),
                PublishOutcome::Stored
            );
        }
        let first = store
            .poll_events("sub", "activity.session.ended", "activity-tracker", 10)
            .unwrap();
        assert_eq!(first.len(), 3);
        assert_eq!(first[0].publisher_seq, 1);
        // Polling alone does not advance: same batch again.
        let again = store
            .poll_events("sub", "activity.session.ended", "activity-tracker", 10)
            .unwrap();
        assert_eq!(again.len(), 3);
        store
            .ack_event("sub", "activity.session.ended", "activity-tracker", 2)
            .unwrap();
    }
    // After reopen, only the unacked event is redelivered.
    let store = Store::open(&path).unwrap();
    let rest = store
        .poll_events("sub", "activity.session.ended", "activity-tracker", 10)
        .unwrap();
    assert_eq!(rest.len(), 1);
    assert_eq!(rest[0].publisher_seq, 3);
    store
        .ack_event("sub", "activity.session.ended", "activity-tracker", 3)
        .unwrap();
    assert_eq!(
        store
            .poll_events("sub", "activity.session.ended", "activity-tracker", 10)
            .unwrap()
            .len(),
        0
    );
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn duplicate_and_rejected_publications() {
    let store = Store::open_in_memory().unwrap();
    assert_eq!(
        store.publish_event(&event(1)).unwrap(),
        PublishOutcome::Stored
    );
    // Same event_id again.
    assert_eq!(
        store.publish_event(&event(1)).unwrap(),
        PublishOutcome::Duplicate
    );
    // Same (publisher, epoch, seq) under a different event_id.
    let mut clash = event(1);
    clash.event_id = "event-other".to_owned();
    assert_eq!(
        store.publish_event(&clash).unwrap(),
        PublishOutcome::Duplicate
    );
    // Reserved namespace from a non-runtime publisher.
    let mut reserved = event(2);
    reserved.topic = "veytron.provider.ready".to_owned();
    assert!(matches!(
        store.publish_event(&reserved).unwrap(),
        PublishOutcome::Rejected(_)
    ));
    // The runtime itself may publish there.
    reserved.publisher_id = "veytron.host".to_owned();
    assert_eq!(
        store.publish_event(&reserved).unwrap(),
        PublishOutcome::Stored
    );
    // Oversize payload.
    let mut big = event(3);
    big.payload = serde_json::json!({"blob": "x".repeat(300 * 1024)});
    assert!(matches!(
        store.publish_event(&big).unwrap(),
        PublishOutcome::Rejected(_)
    ));
    // Malformed topic and sequence.
    let mut bad = event(4);
    bad.topic = "Not A Topic".to_owned();
    assert!(matches!(
        store.publish_event(&bad).unwrap(),
        PublishOutcome::Rejected(_)
    ));
    let mut bad_seq = event(0);
    bad_seq.event_id = "event-zero".to_owned();
    assert!(matches!(
        store.publish_event(&bad_seq).unwrap(),
        PublishOutcome::Rejected(_)
    ));
}

#[test]
fn poison_event_dead_letters_and_unblocks_queue() {
    let mut store = Store::open_in_memory().unwrap();
    store.publish_event(&event(1)).unwrap();
    store.publish_event(&event(2)).unwrap();
    for failures in 1..5 {
        assert_eq!(
            store
                .nack_event(
                    "sub",
                    "activity.session.ended",
                    "activity-tracker",
                    1,
                    "boom"
                )
                .unwrap(),
            NackOutcome::Retry { failures }
        );
    }
    assert_eq!(
        store
            .nack_event(
                "sub",
                "activity.session.ended",
                "activity-tracker",
                1,
                "boom"
            )
            .unwrap(),
        NackOutcome::DeadLettered
    );
    let letters = store.dead_letters("sub").unwrap();
    assert_eq!(letters.len(), 1);
    assert_eq!(letters[0].event_id.as_deref(), Some("event-1"));
    assert_eq!(letters[0].reason, "boom");
    // Offset advanced past the poison event; seq 2 flows.
    let rest = store
        .poll_events("sub", "activity.session.ended", "activity-tracker", 10)
        .unwrap();
    assert_eq!(rest.len(), 1);
    assert_eq!(rest[0].publisher_seq, 2);
}

#[test]
fn offset_expired_after_retention_purge() {
    let mut store = Store::open_in_memory().unwrap();
    for seq in 1..=3 {
        store.publish_event_at(&event(seq), 10_000).unwrap();
    }
    store
        .ack_event("caught-up", "activity.session.ended", "activity-tracker", 3)
        .unwrap();
    let deleted = store.purge_events_before(20_000).unwrap();
    assert_eq!(deleted, 3);
    // A subscriber that never consumed gets an explicit error, not a
    // silent gap.
    let result = store.poll_events("lagging", "activity.session.ended", "activity-tracker", 10);
    assert!(
        matches!(result, Err(StoreError::OffsetExpired { .. })),
        "expected offset_expired, got {result:?}"
    );
    // The caught-up subscriber is unaffected.
    assert_eq!(
        store
            .poll_events(
                "caught-up",
                "activity.session.ended",
                "activity-tracker",
                10
            )
            .unwrap()
            .len(),
        0
    );
}

#[test]
fn activity_sessions_store_and_retention() {
    let store = Store::open_in_memory().unwrap();
    let mut tracker = SessionTracker::new(false);
    tracker.observe("editor", Some("secret-plan.md"), 0);
    let ended = tracker.observe("browser", Some("mail"), 60_000).unwrap();
    assert_eq!(ended.title, None);
    store.insert_activity_session(&ended).unwrap();

    let old = SessionEnded {
        app: "terminal".to_owned(),
        title: None,
        started_at_ms: 0,
        ended_at_ms: 1_000,
        duration_ms: 1_000,
    };
    store.insert_activity_session(&old).unwrap();
    let sessions = store.activity_sessions().unwrap();
    assert_eq!(sessions.len(), 2);
    assert!(sessions.iter().all(|s| s.title.is_none()));

    // Just over 30 days after the old session ended, retention
    // removes it but keeps the newer one.
    let now = 30_000 + 30 * 24 * 60 * 60 * 1000;
    let deleted = store.purge_expired_activity_sessions(now).unwrap();
    assert_eq!(deleted, 1);
    let sessions = store.activity_sessions().unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].app, "editor");
}
