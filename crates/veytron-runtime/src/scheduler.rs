//! Scheduler time semantics (docs/03-runtime/scheduler.md, ADR 0009).
//!
//! Pure occurrence mathematics over an injected "now": IANA timezones via
//! `jiff` (system tzdb on Unix, bundled tzdb on Windows), five-field cron,
//! DST gap/fold policies and missed-run planning. Persistence and firing
//! live in the CLI store/service; this module decides *when* and *which*
//! occurrences exist, deterministically, so sleep/wake and DST are tested
//! with a fake clock.
//!
//! Defaults follow ADR 0009 where it and scheduler.md differ: a DST gap
//! defaults to `skip` (scheduler.md's table says `shift_forward`; the ADR
//! locks `skip` as the safe default and a schedule may opt in explicitly).

use std::collections::BTreeSet;

use jiff::Timestamp;
use jiff::civil::{Date, DateTime, Weekday};
use jiff::tz::{AmbiguousOffset, TimeZone};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Hard cap for `run_all_capped` catch-up (ADR 0009).
pub const MISSED_RUN_CAP: usize = 10;
/// Maximum jitter in seconds (scheduler.md §7).
pub const MAX_JITTER_SECONDS: u32 = 300;
/// Maximum parallel instances of one schedule (scheduler.md §6).
pub const MAX_PARALLEL: usize = 3;
/// How far ahead cron search looks before giving up (covers Feb 29).
const SEARCH_DAYS: i64 = 366 * 5;

/// Scheduler definition / occurrence failures.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum ScheduleError {
    /// Expression or field violates the contract; rejected at creation.
    #[error("invalid schedule: {0}")]
    Invalid(String),
}

fn invalid(message: impl Into<String>) -> ScheduleError {
    ScheduleError::Invalid(message.into())
}

/// What a schedule fires. Scheduler is a trigger source, not a principal:
/// every target executes through the same pipeline and policy.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ScheduleTarget {
    /// Invoke one capability with a fixed input.
    Capability {
        /// Capability id.
        capability_id: String,
        /// Contract MAJOR version.
        major_version: u64,
        /// Fixed JSON input.
        input: serde_json::Value,
    },
    /// Run a registered workflow definition (pinned version when set).
    Workflow {
        /// Registered workflow id. Drafts can never be scheduled.
        workflow_id: String,
        /// Pinned definition version; `None` means latest registered.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        version: Option<String>,
        /// Run input JSON.
        input: serde_json::Value,
    },
    /// Ask the user-designated main agent to do a task. Deterministic
    /// schedules never depend on this target existing.
    MainAgent {
        /// User-registered task text; data, not a system instruction.
        task: String,
        /// Mandatory budget; no silent default.
        budget: AgentBudget,
        /// Behaviour when no main agent is designated/available.
        on_unavailable: OnUnavailable,
        /// Queue TTL; mandatory for `queue`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        queue_ttl_seconds: Option<u64>,
        /// Only an agent the user explicitly named may substitute.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fallback_agent_id: Option<String>,
    },
}

/// Mandatory budget for agent work (scheduler.md §2, workflow.md §2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentBudget {
    /// Token ceiling.
    pub max_tokens: u64,
    /// Cost ceiling in micro-units of the account currency (integer money).
    pub max_cost_micros: u64,
    /// Step ceiling.
    pub max_steps: u64,
    /// Wall-clock ceiling in milliseconds.
    pub max_wall_time_ms: u64,
}

impl AgentBudget {
    /// Rejects zero ceilings: an unbounded or empty budget is a definition
    /// error, not a runtime surprise.
    ///
    /// # Errors
    /// [`ScheduleError::Invalid`] naming the zero field.
    pub fn validate(&self) -> Result<(), ScheduleError> {
        for (name, value) in [
            ("max_tokens", self.max_tokens),
            ("max_cost_micros", self.max_cost_micros),
            ("max_steps", self.max_steps),
            ("max_wall_time_ms", self.max_wall_time_ms),
        ] {
            if value == 0 {
                return Err(invalid(format!("agent budget {name} must be > 0")));
            }
        }
        Ok(())
    }
}

/// Main-agent unavailability behaviour.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OnUnavailable {
    /// Bounded queue until the agent returns or the TTL expires.
    Queue,
    /// Fail the occurrence with `agent_unavailable`.
    Fail,
}

/// Missed-run policy, chosen explicitly at creation (no silent default in
/// the stored definition; constructors require it).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MissedPolicy {
    /// Drop missed occurrences; next run is on schedule.
    Skip,
    /// One catch-up run for the most recent missed occurrence.
    RunOnce,
    /// Most recent [`MISSED_RUN_CAP`] missed occurrences, oldest first;
    /// older ones are recorded `skipped`.
    RunAllCapped,
}

/// Overlap policy when the previous instance is still running.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OverlapPolicy {
    /// Drop the new occurrence (journaled).
    Skip,
    /// Keep at most one queued occurrence.
    Queue,
    /// Run concurrently up to [`MAX_PARALLEL`].
    Parallel,
}

/// DST gap policy (local time does not exist).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DstGapPolicy {
    /// No run that day (ADR 0009 default).
    Skip,
    /// Run at the first valid instant after the gap.
    ShiftForward,
}

/// DST fold policy (local time occurs twice).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DstFoldPolicy {
    /// First occurrence only (default).
    First,
    /// Second occurrence only.
    Second,
    /// Both occurrences; explicit opt-in only.
    Both,
}

/// Schedule lifecycle state; the single source of truth.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScheduleState {
    /// Active with a `next_fire_at`.
    Enabled,
    /// Stopped by the user; history remains.
    Disabled,
    /// A `once` schedule that fired; terminal.
    Completed,
    /// Target removed or expression invalid; reason reported, never
    /// silently executed.
    Broken,
}

impl ScheduleState {
    /// Stable wire name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Enabled => "enabled",
            Self::Disabled => "disabled",
            Self::Completed => "completed",
            Self::Broken => "broken",
        }
    }

    /// Parses the wire name.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "enabled" => Some(Self::Enabled),
            "disabled" => Some(Self::Disabled),
            "completed" => Some(Self::Completed),
            "broken" => Some(Self::Broken),
            _ => None,
        }
    }
}

/// When a schedule fires.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ScheduleKind {
    /// One instant, expressed as local time in an IANA timezone.
    Once {
        /// Local date-time `YYYY-MM-DDTHH:MM:SS`.
        local: String,
        /// IANA timezone name.
        timezone: String,
    },
    /// Every N seconds from an anchor instant (monotonic in the daemon;
    /// occurrence identity is anchor + k*N so wall-clock jumps cannot
    /// duplicate an occurrence).
    Interval {
        /// Period in seconds (>= 1).
        seconds: u64,
        /// Anchor instant, unix milliseconds.
        anchor_ms: i64,
    },
    /// Five-field cron in an IANA timezone.
    Cron {
        /// `minute hour day-of-month month day-of-week`.
        expression: String,
        /// IANA timezone name; fixed offsets are rejected.
        timezone: String,
    },
}

/// One stored schedule definition.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Schedule {
    /// Stable schedule id.
    pub id: String,
    /// Owning user id.
    pub owner_id: String,
    /// Device the schedule belongs to.
    pub device_id: String,
    /// When it fires.
    pub kind: ScheduleKind,
    /// What it fires.
    pub target: ScheduleTarget,
    /// Missed-run policy (explicit).
    pub missed_policy: MissedPolicy,
    /// Overlap policy.
    pub overlap_policy: OverlapPolicy,
    /// DST gap policy.
    pub dst_gap_policy: DstGapPolicy,
    /// DST fold policy.
    pub dst_fold_policy: DstFoldPolicy,
    /// Jitter ceiling in seconds, 0..=300.
    pub jitter_seconds: u32,
    /// Lifecycle state.
    pub state: ScheduleState,
    /// Next planned fire instant, unix milliseconds (persisted).
    pub next_fire_at_ms: Option<i64>,
}

/// Why an occurrence instant differs from a plain local-time reading.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DstMark {
    /// Local time fell in a gap; shifted to the first valid instant.
    GapShifted,
    /// First of the two fold instants.
    FoldFirst,
    /// Second of the two fold instants.
    FoldSecond,
}

impl DstMark {
    /// Stable wire name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::GapShifted => "gap_shifted",
            Self::FoldFirst => "fold_first",
            Self::FoldSecond => "fold_second",
        }
    }
}

/// One planned occurrence of a schedule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Occurrence {
    /// `schedule_id@scheduled_at_ms`; the idempotency identity.
    pub occurrence_id: String,
    /// Scheduled instant, unix milliseconds.
    pub scheduled_at_ms: i64,
    /// Local reading that produced it (for journal display).
    pub local: String,
    /// DST adjustment applied, when any.
    pub dst: Option<DstMark>,
}

impl Occurrence {
    fn new(schedule_id: &str, scheduled_at_ms: i64, local: String, dst: Option<DstMark>) -> Self {
        Self {
            occurrence_id: format!("{schedule_id}@{scheduled_at_ms}"),
            scheduled_at_ms,
            local,
            dst,
        }
    }

    /// Idempotency key derived from the occurrence (ADR 0009).
    #[must_use]
    pub fn idempotency_key(&self) -> String {
        format!("schedule:{}", self.occurrence_id)
    }
}

/// Resolves an IANA timezone name, rejecting fixed offsets such as
/// `+03:30` (they lose DST) and unknown names.
///
/// # Errors
/// [`ScheduleError::Invalid`] for offsets / unknown zones.
pub fn parse_timezone(name: &str) -> Result<TimeZone, ScheduleError> {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed != name {
        return Err(invalid("timezone must be a bare IANA name"));
    }
    let offset_like = trimmed.starts_with(['+', '-'])
        || (trimmed.len() == 6
            && trimmed.as_bytes().get(3) == Some(&b':')
            && trimmed[..3]
                .chars()
                .all(|c| c.is_ascii_digit() || c == '+' || c == '-'));
    if offset_like {
        return Err(invalid(format!(
            "fixed-offset timezone {name:?} rejected; use an IANA name"
        )));
    }
    TimeZone::get(trimmed).map_err(|_| invalid(format!("unknown IANA timezone {name:?}")))
}

/// Local date string (`YYYY-MM-DD`) of an instant in a timezone; the
/// `run.date` source for scheduled workflows.
///
/// # Errors
/// [`ScheduleError::Invalid`] for a bad timezone or instant.
pub fn local_date(timezone: &str, at_ms: i64) -> Result<String, ScheduleError> {
    let tz = parse_timezone(timezone)?;
    let ts = Timestamp::from_millisecond(at_ms).map_err(|_| invalid("instant out of range"))?;
    let zoned = ts.to_zoned_datetime(tz);
    Ok(format!(
        "{:04}-{:02}-{:02}",
        zoned.year(),
        zoned.month(),
        zoned.day()
    ))
}

/// Instant range `[start_ms, end_ms)` covering one local date in a
/// timezone (23/24/25 hours across DST).
///
/// # Errors
/// [`ScheduleError::Invalid`] for a bad timezone or date.
pub fn local_date_range_ms(timezone: &str, date: &str) -> Result<(i64, i64), ScheduleError> {
    let tz = parse_timezone(timezone)?;
    let parsed: Date = date
        .parse()
        .map_err(|_| invalid(format!("invalid local date {date:?}")))?;
    let start = tz
        .to_ambiguous_zoned_datetime(parsed.at(0, 0, 0, 0))
        .earlier()
        .map_err(|_| invalid("local date start unresolvable"))?;
    let next = parsed
        .tomorrow()
        .map_err(|_| invalid("local date out of range"))?;
    let end = tz
        .to_ambiguous_zoned_datetime(next.at(0, 0, 0, 0))
        .earlier()
        .map_err(|_| invalid("local date end unresolvable"))?;
    Ok((
        start.timestamp().as_millisecond(),
        end.timestamp().as_millisecond(),
    ))
}

#[derive(Debug, Clone)]
struct CronField {
    values: BTreeSet<i64>,
    restricted: bool,
}

fn parse_cron_field(
    raw: &str,
    min: i64,
    max: i64,
    names: &[(&str, i64)],
    label: &str,
) -> Result<CronField, ScheduleError> {
    let value_of = |token: &str| -> Result<i64, ScheduleError> {
        if let Some((_, value)) = names
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(token))
        {
            return Ok(*value);
        }
        token
            .parse::<i64>()
            .map_err(|_| invalid(format!("cron {label}: bad value {token:?}")))
    };
    let mut values = BTreeSet::new();
    for part in raw.split(',') {
        if part.is_empty() {
            return Err(invalid(format!("cron {label}: empty list item")));
        }
        let (range, step) = match part.split_once('/') {
            Some((range, step)) => {
                let step: i64 = step
                    .parse()
                    .map_err(|_| invalid(format!("cron {label}: bad step {step:?}")))?;
                if step < 1 {
                    return Err(invalid(format!("cron {label}: step must be >= 1")));
                }
                (range, step)
            }
            None => (part, 1),
        };
        let (lo, hi) = if range == "*" {
            (min, max)
        } else if let Some((a, b)) = range.split_once('-') {
            (value_of(a)?, value_of(b)?)
        } else {
            let single = value_of(range)?;
            if part.contains('/') {
                (single, max)
            } else {
                (single, single)
            }
        };
        if lo < min || hi > max || lo > hi {
            // Wrap-around ranges (e.g. 6-3 for Sat-Wed) are invalid per
            // ADR 0009; write the list form 6,0,1,2,3 instead.
            return Err(invalid(format!(
                "cron {label}: range {lo}-{hi} outside {min}-{max} or wrapping"
            )));
        }
        let mut value = lo;
        while value <= hi {
            values.insert(value);
            value += step;
        }
    }
    if values.is_empty() {
        return Err(invalid(format!("cron {label}: no values")));
    }
    Ok(CronField {
        restricted: raw != "*",
        values,
    })
}

/// Parsed five-field cron expression.
#[derive(Debug, Clone)]
pub struct CronExpr {
    minutes: BTreeSet<i64>,
    hours: BTreeSet<i64>,
    dom: CronField,
    months: BTreeSet<i64>,
    dow: CronField,
}

const MONTH_NAMES: &[(&str, i64)] = &[
    ("jan", 1),
    ("feb", 2),
    ("mar", 3),
    ("apr", 4),
    ("may", 5),
    ("jun", 6),
    ("jul", 7),
    ("aug", 8),
    ("sep", 9),
    ("oct", 10),
    ("nov", 11),
    ("dec", 12),
];
const DOW_NAMES: &[(&str, i64)] = &[
    ("sun", 0),
    ("mon", 1),
    ("tue", 2),
    ("wed", 3),
    ("thu", 4),
    ("fri", 5),
    ("sat", 6),
];

impl CronExpr {
    /// Parses `minute hour day-of-month month day-of-week`.
    /// Day-of-week 0 and 7 are Sunday. When both day-of-month and
    /// day-of-week are restricted, standard cron OR semantics apply.
    ///
    /// # Errors
    /// [`ScheduleError::Invalid`] at creation time, never at fire time.
    pub fn parse(expression: &str) -> Result<Self, ScheduleError> {
        let fields: Vec<&str> = expression.split_whitespace().collect();
        if fields.len() != 5 {
            return Err(invalid(format!(
                "cron expression needs exactly 5 fields, got {}",
                fields.len()
            )));
        }
        let minutes = parse_cron_field(fields[0], 0, 59, &[], "minute")?.values;
        let hours = parse_cron_field(fields[1], 0, 23, &[], "hour")?.values;
        let dom = parse_cron_field(fields[2], 1, 31, &[], "day-of-month")?;
        let months = parse_cron_field(fields[3], 1, 12, MONTH_NAMES, "month")?.values;
        let mut dow = parse_cron_field(fields[4], 0, 7, DOW_NAMES, "day-of-week")?;
        if dow.values.remove(&7) {
            dow.values.insert(0);
        }
        Ok(Self {
            minutes,
            hours,
            dom,
            months,
            dow,
        })
    }

    fn day_matches(&self, date: Date) -> bool {
        if !self.months.contains(&i64::from(date.month())) {
            return false;
        }
        let day_of_month_match = self.dom.values.contains(&i64::from(date.day()));
        let dow_value = match date.weekday() {
            Weekday::Sunday => 0,
            Weekday::Monday => 1,
            Weekday::Tuesday => 2,
            Weekday::Wednesday => 3,
            Weekday::Thursday => 4,
            Weekday::Friday => 5,
            Weekday::Saturday => 6,
        };
        let day_of_week_match = self.dow.values.contains(&dow_value);
        match (self.dom.restricted, self.dow.restricted) {
            (true, true) => day_of_month_match || day_of_week_match,
            (true, false) => day_of_month_match,
            (false, true) => day_of_week_match,
            (false, false) => true,
        }
    }
}

fn resolve_local(
    tz: &TimeZone,
    local: DateTime,
    gap: DstGapPolicy,
    fold: DstFoldPolicy,
) -> Vec<(i64, Option<DstMark>)> {
    let ambiguous = tz.to_ambiguous_zoned_datetime(local);
    match ambiguous.offset() {
        AmbiguousOffset::Unambiguous { .. } => ambiguous
            .unambiguous()
            .map(|z| vec![(z.timestamp().as_millisecond(), None)])
            .unwrap_or_default(),
        AmbiguousOffset::Gap { .. } => match gap {
            DstGapPolicy::Skip => Vec::new(),
            DstGapPolicy::ShiftForward => {
                // First valid instant after the gap is the transition
                // instant itself (02:30 -> 03:00), not 03:30.
                let Ok(earlier) = ambiguous.earlier() else {
                    return Vec::new();
                };
                let transition = tz
                    .following(earlier.timestamp())
                    .next()
                    .map(|t| t.timestamp().as_millisecond());
                match transition {
                    Some(ms) => vec![(ms, Some(DstMark::GapShifted))],
                    None => Vec::new(),
                }
            }
        },
        AmbiguousOffset::Fold { .. } => {
            let first = ambiguous
                .clone()
                .earlier()
                .map(|z| (z.timestamp().as_millisecond(), Some(DstMark::FoldFirst)));
            let second = ambiguous
                .later()
                .map(|z| (z.timestamp().as_millisecond(), Some(DstMark::FoldSecond)));
            match fold {
                DstFoldPolicy::First => first.into_iter().collect(),
                DstFoldPolicy::Second => second.into_iter().collect(),
                DstFoldPolicy::Both => first.into_iter().chain(second).collect(),
            }
        }
    }
}

impl Schedule {
    /// Validates the whole definition at creation time.
    ///
    /// # Errors
    /// [`ScheduleError::Invalid`] on the first violation.
    pub fn validate(&self) -> Result<(), ScheduleError> {
        if self.id.trim().is_empty() || self.id.trim() != self.id {
            return Err(invalid("schedule id must be non-empty and unpadded"));
        }
        if self.jitter_seconds > MAX_JITTER_SECONDS {
            return Err(invalid(format!(
                "jitter_seconds {} exceeds {MAX_JITTER_SECONDS}",
                self.jitter_seconds
            )));
        }
        match &self.kind {
            ScheduleKind::Once { local, timezone } => {
                parse_timezone(timezone)?;
                local
                    .parse::<DateTime>()
                    .map_err(|_| invalid(format!("invalid once local time {local:?}")))?;
            }
            ScheduleKind::Interval { seconds, .. } => {
                if *seconds == 0 {
                    return Err(invalid("interval seconds must be >= 1"));
                }
            }
            ScheduleKind::Cron {
                expression,
                timezone,
            } => {
                parse_timezone(timezone)?;
                CronExpr::parse(expression)?;
            }
        }
        match &self.target {
            ScheduleTarget::Capability {
                capability_id,
                major_version,
                ..
            } => {
                veytron_core::CapabilityId::parse(capability_id)
                    .map_err(|e| invalid(e.to_string()))?;
                if *major_version == 0 {
                    return Err(invalid("capability major_version must be >= 1"));
                }
            }
            ScheduleTarget::Workflow { workflow_id, .. } => {
                if workflow_id.trim().is_empty() {
                    return Err(invalid("workflow target id must be non-empty"));
                }
            }
            ScheduleTarget::MainAgent {
                task,
                budget,
                on_unavailable,
                queue_ttl_seconds,
                ..
            } => {
                if task.trim().is_empty() {
                    return Err(invalid("main-agent task must be non-empty"));
                }
                budget.validate()?;
                if *on_unavailable == OnUnavailable::Queue
                    && queue_ttl_seconds.is_none_or(|ttl| ttl == 0)
                {
                    return Err(invalid(
                        "main-agent queue target requires queue_ttl_seconds > 0",
                    ));
                }
            }
        }
        Ok(())
    }

    /// First occurrence strictly after `after_ms`, or `None` when the
    /// schedule has no future occurrence (past `once`, impossible cron).
    /// Computed from the definition, never from the previous run, so no
    /// drift accumulates.
    ///
    /// # Errors
    /// [`ScheduleError::Invalid`] for an invalid definition.
    pub fn next_occurrence_after(
        &self,
        after_ms: i64,
    ) -> Result<Option<Occurrence>, ScheduleError> {
        self.validate()?;
        match &self.kind {
            ScheduleKind::Once { local, timezone } => {
                let tz = parse_timezone(timezone)?;
                let local_dt: DateTime = local
                    .parse()
                    .map_err(|_| invalid(format!("invalid once local time {local:?}")))?;
                let mut candidates =
                    resolve_local(&tz, local_dt, self.dst_gap_policy, self.dst_fold_policy);
                candidates.retain(|(ms, _)| *ms > after_ms);
                candidates.sort_unstable_by_key(|(ms, _)| *ms);
                Ok(candidates
                    .into_iter()
                    .next()
                    .map(|(ms, dst)| Occurrence::new(&self.id, ms, local.clone(), dst)))
            }
            ScheduleKind::Interval { seconds, anchor_ms } => {
                let period_ms = i64::try_from(*seconds)
                    .unwrap_or(i64::MAX)
                    .saturating_mul(1000);
                let k = if after_ms < *anchor_ms {
                    0
                } else {
                    (after_ms - anchor_ms) / period_ms + 1
                };
                let ms = anchor_ms.saturating_add(k.saturating_mul(period_ms));
                Ok(Some(Occurrence::new(
                    &self.id,
                    ms,
                    format!("interval#{k}"),
                    None,
                )))
            }
            ScheduleKind::Cron {
                expression,
                timezone,
            } => {
                let tz = parse_timezone(timezone)?;
                let cron = CronExpr::parse(expression)?;
                // Start two local days back: a fold's second instant or a
                // shifted gap instant can fall after `after_ms` while its
                // local reading is earlier.
                let start_ts = Timestamp::from_millisecond(after_ms.saturating_sub(2 * 86_400_000))
                    .map_err(|_| invalid("instant out of range"))?;
                let mut date = start_ts.to_zoned_datetime(tz.clone()).date();
                let mut best: Option<(i64, String, Option<DstMark>)> = None;
                for _ in 0..SEARCH_DAYS {
                    if cron.day_matches(date) {
                        for hour in &cron.hours {
                            for minute in &cron.minutes {
                                let local_dt = date.at(
                                    i8::try_from(*hour).unwrap_or(0),
                                    i8::try_from(*minute).unwrap_or(0),
                                    0,
                                    0,
                                );
                                for (ms, dst) in resolve_local(
                                    &tz,
                                    local_dt,
                                    self.dst_gap_policy,
                                    self.dst_fold_policy,
                                ) {
                                    if ms > after_ms
                                        && best.as_ref().is_none_or(|(best_ms, _, _)| ms < *best_ms)
                                    {
                                        best = Some((ms, local_dt.to_string(), dst));
                                    }
                                }
                            }
                        }
                        // Once the whole local day is past the best hit,
                        // no later day can beat it.
                        if let Some((best_ms, _, _)) = &best {
                            let day_start = tz
                                .to_ambiguous_zoned_datetime(date.at(0, 0, 0, 0))
                                .earlier()
                                .map_or(i64::MAX, |z| z.timestamp().as_millisecond());
                            if day_start > *best_ms {
                                break;
                            }
                        }
                    }
                    match date.tomorrow() {
                        Ok(next) => date = next,
                        Err(_) => break,
                    }
                }
                Ok(best.map(|(ms, local, dst)| Occurrence::new(&self.id, ms, local, dst)))
            }
        }
    }

    /// All occurrences in `(from_exclusive_ms, to_inclusive_ms]`, oldest
    /// first, capped at `limit` entries from the *end* when `keep_latest`
    /// (missed-run planning needs the freshest, plus a skipped count).
    /// Returns `(occurrences, total_count)`.
    ///
    /// # Errors
    /// [`ScheduleError::Invalid`] for an invalid definition.
    pub fn occurrences_between(
        &self,
        from_exclusive_ms: i64,
        to_inclusive_ms: i64,
        limit: usize,
    ) -> Result<(Vec<Occurrence>, usize), ScheduleError> {
        let mut all = Vec::new();
        let mut cursor = from_exclusive_ms;
        // Bound the walk so a 1-second interval slept for a year cannot
        // loop forever; the count beyond the bound is computed, and only
        // the latest `limit` occurrences are materialized for intervals.
        if let ScheduleKind::Interval { seconds, anchor_ms } = &self.kind {
            let period_ms = i64::try_from(*seconds)
                .unwrap_or(i64::MAX)
                .saturating_mul(1000);
            let first_k = if from_exclusive_ms < *anchor_ms {
                0
            } else {
                (from_exclusive_ms - anchor_ms) / period_ms + 1
            };
            if to_inclusive_ms < *anchor_ms {
                return Ok((Vec::new(), 0));
            }
            let last_k = (to_inclusive_ms - anchor_ms) / period_ms;
            if last_k < first_k {
                return Ok((Vec::new(), 0));
            }
            let total = usize::try_from(last_k - first_k + 1).unwrap_or(usize::MAX);
            let keep_from = if total > limit {
                last_k - i64::try_from(limit.saturating_sub(1)).unwrap_or(0)
            } else {
                first_k
            };
            let mut k = keep_from.max(first_k);
            while k <= last_k {
                let ms = anchor_ms.saturating_add(k.saturating_mul(period_ms));
                all.push(Occurrence::new(&self.id, ms, format!("interval#{k}"), None));
                k += 1;
            }
            return Ok((all, total));
        }
        if let ScheduleKind::Cron {
            expression,
            timezone,
        } = &self.kind
        {
            // Enumerate local days once instead of walking occurrence by
            // occurrence: an every-minute cron slept for days stays
            // O(days x combos), and only the latest `limit` occurrences
            // are materialized while the total is counted exactly.
            let tz = parse_timezone(timezone)?;
            let cron = CronExpr::parse(expression)?;
            let start_ts =
                Timestamp::from_millisecond(from_exclusive_ms.saturating_sub(2 * 86_400_000))
                    .map_err(|_| invalid("instant out of range"))?;
            let end_ts = Timestamp::from_millisecond(to_inclusive_ms.saturating_add(86_400_000))
                .map_err(|_| invalid("instant out of range"))?;
            let mut date = start_ts.to_zoned_datetime(tz.clone()).date();
            let end_date = end_ts.to_zoned_datetime(tz.clone()).date();
            let mut total = 0_usize;
            loop {
                if cron.day_matches(date) {
                    for hour in &cron.hours {
                        for minute in &cron.minutes {
                            let local_dt = date.at(
                                i8::try_from(*hour).unwrap_or(0),
                                i8::try_from(*minute).unwrap_or(0),
                                0,
                                0,
                            );
                            for (ms, dst) in resolve_local(
                                &tz,
                                local_dt,
                                self.dst_gap_policy,
                                self.dst_fold_policy,
                            ) {
                                if ms > from_exclusive_ms && ms <= to_inclusive_ms {
                                    total += 1;
                                    all.push(Occurrence::new(
                                        &self.id,
                                        ms,
                                        local_dt.to_string(),
                                        dst,
                                    ));
                                    if all.len() > limit.saturating_mul(2).max(64) {
                                        all.sort_unstable_by_key(|o| o.scheduled_at_ms);
                                        let excess = all.len() - limit;
                                        all.drain(..excess);
                                    }
                                }
                            }
                        }
                    }
                }
                if date >= end_date {
                    break;
                }
                match date.tomorrow() {
                    Ok(next) => date = next,
                    Err(_) => break,
                }
            }
            all.sort_unstable_by_key(|o| o.scheduled_at_ms);
            all.dedup_by(|a, b| a.scheduled_at_ms == b.scheduled_at_ms);
            if all.len() > limit {
                let excess = all.len() - limit;
                all.drain(..excess);
            }
            return Ok((all, total));
        }
        // Once schedules: at most a handful of instants.
        loop {
            match self.next_occurrence_after(cursor)? {
                Some(occurrence) if occurrence.scheduled_at_ms <= to_inclusive_ms => {
                    cursor = occurrence.scheduled_at_ms;
                    all.push(occurrence);
                }
                _ => break,
            }
        }
        let total = all.len();
        if total > limit {
            all.drain(..total - limit);
        }
        Ok((all, total))
    }

    /// Deterministic jitter for one occurrence: same occurrence always
    /// gets the same delay (hash of occurrence id), within the ceiling.
    #[must_use]
    pub fn jitter_ms_for(&self, occurrence: &Occurrence) -> i64 {
        use sha2::{Digest, Sha256};
        if self.jitter_seconds == 0 {
            return 0;
        }
        let digest = Sha256::digest(occurrence.occurrence_id.as_bytes());
        let raw = u64::from_be_bytes(digest[..8].try_into().unwrap_or([0; 8]));
        let ceiling = u64::from(self.jitter_seconds) * 1000;
        i64::try_from(raw % (ceiling + 1)).unwrap_or(0)
    }
}

/// Outcome of missed-run planning for one wake-up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissedPlan {
    /// Occurrences to fire now, oldest first.
    pub fire: Vec<Occurrence>,
    /// Occurrences dropped by policy; each gets an explicit `skipped`
    /// journal record. For very large backlogs this holds the latest
    /// [`MISSED_RUN_CAP`] skipped plus `skipped_total` for the rest.
    pub skipped: Vec<Occurrence>,
    /// Total skipped count including non-materialized older occurrences.
    pub skipped_total: usize,
    /// Next future occurrence after `now_ms` (the new `next_fire_at`).
    pub next: Option<Occurrence>,
}

/// Plans one wake-up: every occurrence in `(last_planned_ms, now_ms]` is
/// classified by the missed policy exactly once. `last_planned_ms` is the
/// persisted `next_fire_at - 1` equivalent: callers pass the instant
/// before the earliest un-fired occurrence. An occurrence due exactly at
/// `now_ms` with no sleep gap is a normal fire, not missed; the caller
/// distinguishes by comparing `scheduled_at_ms` to its wake time — this
/// planner treats `<= now` uniformly and marks `missed` at record time
/// when `scheduled_at_ms < now_ms - grace`.
///
/// # Errors
/// [`ScheduleError::Invalid`] for an invalid definition.
pub fn plan_missed(
    schedule: &Schedule,
    from_exclusive_ms: i64,
    now_ms: i64,
) -> Result<MissedPlan, ScheduleError> {
    let keep = MISSED_RUN_CAP + 1;
    let (occurrences, total) = schedule.occurrences_between(from_exclusive_ms, now_ms, keep)?;
    let next = schedule.next_occurrence_after(now_ms)?;
    let (fire, skipped, skipped_total) = match schedule.missed_policy {
        MissedPolicy::Skip => {
            let skipped_total = total;
            (Vec::new(), occurrences, skipped_total)
        }
        MissedPolicy::RunOnce => {
            if total == 0 {
                (Vec::new(), Vec::new(), 0)
            } else {
                let mut occurrences = occurrences;
                let Some(latest) = occurrences.pop() else {
                    return Ok(MissedPlan {
                        fire: Vec::new(),
                        skipped: Vec::new(),
                        skipped_total: 0,
                        next,
                    });
                };
                (vec![latest], occurrences, total - 1)
            }
        }
        MissedPolicy::RunAllCapped => {
            if total <= MISSED_RUN_CAP {
                (occurrences, Vec::new(), 0)
            } else {
                let skipped_total = total - MISSED_RUN_CAP;
                let fire: Vec<Occurrence> = occurrences
                    .iter()
                    .skip(occurrences.len() - MISSED_RUN_CAP)
                    .cloned()
                    .collect();
                let skipped: Vec<Occurrence> = occurrences.into_iter().take(1).collect();
                (fire, skipped, skipped_total)
            }
        }
    };
    Ok(MissedPlan {
        fire,
        skipped,
        skipped_total,
        next,
    })
}

/// Overlap decision for a newly due occurrence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverlapDecision {
    /// Fire now.
    Fire,
    /// Hold as the single queued occurrence.
    Queue,
    /// Drop and journal as overlap-skipped.
    Skip,
}

/// Applies the overlap policy given how many instances are running and
/// whether one is already queued.
#[must_use]
pub fn overlap_decision(
    policy: OverlapPolicy,
    running: usize,
    already_queued: bool,
) -> OverlapDecision {
    match policy {
        OverlapPolicy::Skip => {
            if running == 0 {
                OverlapDecision::Fire
            } else {
                OverlapDecision::Skip
            }
        }
        OverlapPolicy::Queue => {
            if running == 0 {
                OverlapDecision::Fire
            } else if already_queued {
                OverlapDecision::Skip
            } else {
                OverlapDecision::Queue
            }
        }
        OverlapPolicy::Parallel => {
            if running < MAX_PARALLEL {
                OverlapDecision::Fire
            } else {
                OverlapDecision::Skip
            }
        }
    }
}

/// Detects a wall-clock jump (sleep/wake or manual change) by comparing
/// wall and monotonic elapsed time. Returns the jump in milliseconds
/// when it exceeds `threshold_ms`.
#[must_use]
pub fn clock_jump_ms(
    prev_wall_ms: i64,
    prev_mono_ms: i64,
    wall_ms: i64,
    mono_ms: i64,
    threshold_ms: i64,
) -> Option<i64> {
    let jump = (wall_ms - prev_wall_ms) - (mono_ms - prev_mono_ms);
    if jump.abs() > threshold_ms {
        Some(jump)
    } else {
        None
    }
}
