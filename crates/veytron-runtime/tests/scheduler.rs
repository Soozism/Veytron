//! Scheduler semantics with a fake clock: DST gap/fold, missed-run
//! policies, overlap, validation denials (docs/03-runtime/scheduler.md).
#![allow(clippy::expect_used, clippy::unwrap_used)]

use veytron_runtime::{
    DstFoldPolicy, DstGapPolicy, DstMark, MissedPolicy, OverlapDecision, OverlapPolicy, Schedule,
    ScheduleKind, ScheduleState, ScheduleTarget, clock_jump_ms, local_date, local_date_range_ms,
    overlap_decision, plan_missed,
};

fn cron_schedule(expression: &str, timezone: &str) -> Schedule {
    Schedule {
        id: "sched-1".to_owned(),
        owner_id: "local-owner".to_owned(),
        device_id: "local-device".to_owned(),
        kind: ScheduleKind::Cron {
            expression: expression.to_owned(),
            timezone: timezone.to_owned(),
        },
        target: ScheduleTarget::Workflow {
            workflow_id: "daily-report".to_owned(),
            version: None,
            input: serde_json::json!({}),
        },
        missed_policy: MissedPolicy::RunOnce,
        overlap_policy: OverlapPolicy::Queue,
        dst_gap_policy: DstGapPolicy::Skip,
        dst_fold_policy: DstFoldPolicy::First,
        jitter_seconds: 0,
        state: ScheduleState::Enabled,
        next_fire_at_ms: None,
    }
}

/// Unix ms for a UTC instant given as local reading in UTC.
fn utc_ms(local: &str) -> i64 {
    let schedule = Schedule {
        kind: ScheduleKind::Once {
            local: local.to_owned(),
            timezone: "UTC".to_owned(),
        },
        ..cron_schedule("0 0 * * *", "UTC")
    };
    schedule
        .next_occurrence_after(0)
        .expect("valid")
        .expect("occurrence")
        .scheduled_at_ms
}

#[test]
fn workday_cron_tehran_fires_1830_local() {
    // Sat-Wed 18:30 Asia/Tehran (UTC+03:30, no DST): 15:00 UTC.
    let schedule = cron_schedule("30 18 * * 6,0,1,2,3", "Asia/Tehran");
    // 2026-12-26 is a Saturday.
    let after = utc_ms("2026-12-26T00:00:00");
    let next = schedule
        .next_occurrence_after(after)
        .expect("valid")
        .expect("occurrence");
    assert_eq!(next.scheduled_at_ms, utc_ms("2026-12-26T15:00:00"));
    assert_eq!(
        next.occurrence_id,
        format!("sched-1@{}", next.scheduled_at_ms)
    );
    // Thursday/Friday are skipped: after Wednesday 18:30 Tehran the next
    // is Saturday.
    let wednesday = utc_ms("2026-12-30T15:00:00");
    let next = schedule
        .next_occurrence_after(wednesday)
        .expect("valid")
        .expect("occurrence");
    assert_eq!(next.scheduled_at_ms, utc_ms("2027-01-02T15:00:00"));
}

#[test]
fn dst_gap_skip_and_shift_forward() {
    // America/New_York 2026-03-08: 02:00 -> 03:00, 02:30 does not exist.
    let after = utc_ms("2026-03-07T12:00:00");
    let mut schedule = cron_schedule("30 2 * * *", "America/New_York");
    schedule.dst_gap_policy = DstGapPolicy::Skip;
    let next = schedule
        .next_occurrence_after(after)
        .expect("valid")
        .expect("occurrence");
    // Skipped on the 8th; next is 2026-03-09 02:30 EDT = 06:30 UTC.
    assert_eq!(next.scheduled_at_ms, utc_ms("2026-03-09T06:30:00"));
    assert_eq!(next.dst, None);

    schedule.dst_gap_policy = DstGapPolicy::ShiftForward;
    let next = schedule
        .next_occurrence_after(after)
        .expect("valid")
        .expect("occurrence");
    // First valid instant after the gap: 03:00 EDT = 07:00 UTC.
    assert_eq!(next.scheduled_at_ms, utc_ms("2026-03-08T07:00:00"));
    assert_eq!(next.dst, Some(DstMark::GapShifted));
    // And it does not fire again that day.
    let following = schedule
        .next_occurrence_after(next.scheduled_at_ms)
        .expect("valid")
        .expect("occurrence");
    assert_eq!(following.scheduled_at_ms, utc_ms("2026-03-09T06:30:00"));
}

#[test]
fn dst_fold_first_second_both() {
    // America/New_York 2026-11-01: 01:30 occurs at UTC-4 and UTC-5.
    let after = utc_ms("2026-10-31T12:00:00");
    let mut schedule = cron_schedule("30 1 * * *", "America/New_York");

    schedule.dst_fold_policy = DstFoldPolicy::First;
    let next = schedule
        .next_occurrence_after(after)
        .expect("valid")
        .expect("occurrence");
    assert_eq!(next.scheduled_at_ms, utc_ms("2026-11-01T05:30:00"));
    assert_eq!(next.dst, Some(DstMark::FoldFirst));
    let following = schedule
        .next_occurrence_after(next.scheduled_at_ms)
        .expect("valid")
        .expect("occurrence");
    assert_eq!(following.scheduled_at_ms, utc_ms("2026-11-02T06:30:00"));

    schedule.dst_fold_policy = DstFoldPolicy::Second;
    let next = schedule
        .next_occurrence_after(after)
        .expect("valid")
        .expect("occurrence");
    assert_eq!(next.scheduled_at_ms, utc_ms("2026-11-01T06:30:00"));
    assert_eq!(next.dst, Some(DstMark::FoldSecond));

    schedule.dst_fold_policy = DstFoldPolicy::Both;
    let (occurrences, total) = schedule
        .occurrences_between(after, utc_ms("2026-11-02T00:00:00"), 10)
        .expect("valid");
    assert_eq!(total, 2);
    assert_eq!(
        occurrences[0].scheduled_at_ms,
        utc_ms("2026-11-01T05:30:00")
    );
    assert_eq!(
        occurrences[1].scheduled_at_ms,
        utc_ms("2026-11-01T06:30:00")
    );
    assert_ne!(occurrences[0].occurrence_id, occurrences[1].occurrence_id);
}

#[test]
fn missed_policies_after_sleep() {
    // Daily 18:30 Tehran; laptop asleep for three days.
    let mut schedule = cron_schedule("30 18 * * *", "Asia/Tehran");
    let from = utc_ms("2026-12-25T15:00:00"); // last fired occurrence
    let now = utc_ms("2026-12-28T16:00:00"); // woke after 3 missed

    schedule.missed_policy = MissedPolicy::Skip;
    let plan = plan_missed(&schedule, from, now).expect("valid");
    assert_eq!(plan.fire.len(), 0);
    assert_eq!(plan.skipped_total, 3);
    assert_eq!(
        plan.next.expect("next").scheduled_at_ms,
        utc_ms("2026-12-29T15:00:00")
    );

    schedule.missed_policy = MissedPolicy::RunOnce;
    let plan = plan_missed(&schedule, from, now).expect("valid");
    assert_eq!(plan.fire.len(), 1);
    assert_eq!(plan.fire[0].scheduled_at_ms, utc_ms("2026-12-28T15:00:00"));
    assert_eq!(plan.skipped_total, 2);

    schedule.missed_policy = MissedPolicy::RunAllCapped;
    let plan = plan_missed(&schedule, from, now).expect("valid");
    assert_eq!(plan.fire.len(), 3);
    assert_eq!(plan.skipped_total, 0);
    assert!(
        plan.fire
            .windows(2)
            .all(|w| w[0].scheduled_at_ms < w[1].scheduled_at_ms)
    );
}

#[test]
fn run_all_capped_caps_at_ten() {
    let mut schedule = Schedule {
        kind: ScheduleKind::Interval {
            seconds: 3600,
            anchor_ms: 0,
        },
        ..cron_schedule("0 0 * * *", "UTC")
    };
    schedule.missed_policy = MissedPolicy::RunAllCapped;
    // 25 hourly occurrences missed.
    let plan = plan_missed(&schedule, -1, 24 * 3600 * 1000).expect("valid");
    assert_eq!(plan.fire.len(), 10);
    assert_eq!(plan.skipped_total, 15);
    // Freshest ten, oldest first.
    assert_eq!(plan.fire[0].scheduled_at_ms, 15 * 3600 * 1000);
    assert_eq!(plan.fire[9].scheduled_at_ms, 24 * 3600 * 1000);
}

#[test]
fn interval_occurrences_are_anchor_based() {
    let schedule = Schedule {
        kind: ScheduleKind::Interval {
            seconds: 900,
            anchor_ms: 1_000_000,
        },
        ..cron_schedule("0 0 * * *", "UTC")
    };
    let next = schedule
        .next_occurrence_after(1_000_000)
        .expect("valid")
        .expect("occurrence");
    assert_eq!(next.scheduled_at_ms, 1_900_000);
    // A wall-clock jump backwards cannot re-create the same occurrence:
    // identity is anchor + k*period.
    let (occurrences, total) = schedule
        .occurrences_between(1_000_000, 3_700_000, 10)
        .expect("valid");
    assert_eq!(total, 3);
    assert_eq!(occurrences[2].occurrence_id, "sched-1@3700000");
}

#[test]
fn once_in_past_has_no_next() {
    let schedule = Schedule {
        kind: ScheduleKind::Once {
            local: "2026-01-01T09:00:00".to_owned(),
            timezone: "Asia/Tehran".to_owned(),
        },
        ..cron_schedule("0 0 * * *", "UTC")
    };
    assert_eq!(
        schedule
            .next_occurrence_after(utc_ms("2026-06-01T00:00:00"))
            .expect("valid"),
        None
    );
}

#[test]
fn invalid_definitions_rejected_at_creation() {
    // Fixed offset timezone loses DST: rejected.
    let schedule = cron_schedule("30 18 * * *", "+03:30");
    assert!(schedule.validate().is_err());
    // Unknown zone.
    let schedule = cron_schedule("30 18 * * *", "Mars/Olympus");
    assert!(schedule.validate().is_err());
    // Wrap-around weekday range: write 6,0,1,2,3 instead (ADR 0009).
    let schedule = cron_schedule("30 18 * * 6-3", "Asia/Tehran");
    assert!(schedule.validate().is_err());
    // Six fields (seconds) not supported.
    let schedule = cron_schedule("0 30 18 * * *", "Asia/Tehran");
    assert!(schedule.validate().is_err());
    // Out-of-range minute.
    let schedule = cron_schedule("60 18 * * *", "Asia/Tehran");
    assert!(schedule.validate().is_err());
    // Jitter ceiling.
    let mut schedule = cron_schedule("30 18 * * *", "Asia/Tehran");
    schedule.jitter_seconds = 301;
    assert!(schedule.validate().is_err());
    // Main-agent target without queue TTL / with zero budget.
    let mut schedule = cron_schedule("30 18 * * *", "Asia/Tehran");
    schedule.target = ScheduleTarget::MainAgent {
        task: "summarize".to_owned(),
        budget: veytron_runtime::AgentBudget {
            max_tokens: 1000,
            max_cost_micros: 1000,
            max_steps: 5,
            max_wall_time_ms: 60_000,
        },
        on_unavailable: veytron_runtime::OnUnavailable::Queue,
        queue_ttl_seconds: None,
        fallback_agent_id: None,
    };
    assert!(schedule.validate().is_err());
}

#[test]
fn cron_steps_lists_and_names() {
    let schedule = cron_schedule("*/15 9-17 * jan mon-fri", "UTC");
    let next = schedule
        .next_occurrence_after(utc_ms("2027-01-01T08:00:00")) // Friday
        .expect("valid")
        .expect("occurrence");
    assert_eq!(next.scheduled_at_ms, utc_ms("2027-01-01T09:00:00"));
    let next = schedule
        .next_occurrence_after(utc_ms("2027-01-01T09:07:00"))
        .expect("valid")
        .expect("occurrence");
    assert_eq!(next.scheduled_at_ms, utc_ms("2027-01-01T09:15:00"));
    // Feb 29 cron resolves within the search horizon.
    let schedule = cron_schedule("0 12 29 2 *", "UTC");
    let next = schedule
        .next_occurrence_after(utc_ms("2027-03-01T00:00:00"))
        .expect("valid")
        .expect("occurrence");
    assert_eq!(next.scheduled_at_ms, utc_ms("2028-02-29T12:00:00"));
}

#[test]
fn overlap_policies() {
    assert_eq!(
        overlap_decision(OverlapPolicy::Skip, 0, false),
        OverlapDecision::Fire
    );
    assert_eq!(
        overlap_decision(OverlapPolicy::Skip, 1, false),
        OverlapDecision::Skip
    );
    assert_eq!(
        overlap_decision(OverlapPolicy::Queue, 1, false),
        OverlapDecision::Queue
    );
    assert_eq!(
        overlap_decision(OverlapPolicy::Queue, 1, true),
        OverlapDecision::Skip
    );
    assert_eq!(
        overlap_decision(OverlapPolicy::Parallel, 2, false),
        OverlapDecision::Fire
    );
    assert_eq!(
        overlap_decision(OverlapPolicy::Parallel, 3, false),
        OverlapDecision::Skip
    );
}

#[test]
fn jitter_is_deterministic_and_bounded() {
    let mut schedule = cron_schedule("30 18 * * *", "Asia/Tehran");
    schedule.jitter_seconds = 300;
    let occurrence = schedule
        .next_occurrence_after(utc_ms("2026-12-26T00:00:00"))
        .expect("valid")
        .expect("occurrence");
    let first = schedule.jitter_ms_for(&occurrence);
    assert_eq!(first, schedule.jitter_ms_for(&occurrence));
    assert!((0..=300_000).contains(&first));
}

#[test]
fn clock_jump_detection() {
    // Slept 8h: wall advanced 8h, monotonic (Linux) did not.
    assert_eq!(
        clock_jump_ms(0, 0, 8 * 3600 * 1000, 1000, 2000),
        Some(8 * 3600 * 1000 - 1000)
    );
    // Normal passage: no jump.
    assert_eq!(clock_jump_ms(0, 0, 30_000, 30_100, 2000), None);
}

#[test]
fn local_date_and_range_across_dst() {
    assert_eq!(
        local_date("Asia/Tehran", utc_ms("2026-12-26T21:00:00")).expect("valid"),
        "2026-12-27"
    );
    // Spring-forward day in New York is 23 hours.
    let (start, end) = local_date_range_ms("America/New_York", "2026-03-08").expect("valid");
    assert_eq!(end - start, 23 * 3600 * 1000);
    // Fall-back day is 25 hours.
    let (start, end) = local_date_range_ms("America/New_York", "2026-11-01").expect("valid");
    assert_eq!(end - start, 25 * 3600 * 1000);
}

#[test]
fn every_minute_cron_missed_backlog_counted_exactly() {
    let mut schedule = cron_schedule("* * * * *", "UTC");
    schedule.missed_policy = MissedPolicy::RunAllCapped;
    let from = utc_ms("2026-12-26T00:00:00");
    let now = utc_ms("2026-12-28T00:00:00");
    let plan = plan_missed(&schedule, from, now).expect("valid");
    assert_eq!(plan.fire.len(), 10);
    assert_eq!(plan.skipped_total, 2 * 24 * 60 - 10);
    assert_eq!(plan.fire[9].scheduled_at_ms, now);
}
