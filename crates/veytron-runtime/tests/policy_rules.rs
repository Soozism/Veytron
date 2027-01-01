#![allow(clippy::expect_used, clippy::unwrap_used)]

//! Policy rule expiry, trigger scope and T3 tightening
//! (docs/03-runtime/policy-approval-audit.md §2).

use veytron_core::{CapabilityId, PrincipalKind, SideEffect, TriggerSource, TrustTier};
use veytron_runtime::{
    Decision, MAX_NON_MANUAL_ALLOW_MS, PolicyEngine, PolicyQuery, PolicyRule,
    validate_rule_registration,
};

const NOW: i64 = 1_800_000_000_000;
const DAY_MS: i64 = 24 * 60 * 60 * 1000;

fn cap() -> CapabilityId {
    CapabilityId::parse("file.text.delete").expect("id")
}

fn query(
    side_effect: SideEffect,
    trust_tier: TrustTier,
    principal: PrincipalKind,
    trigger: TriggerSource,
    now_unix_ms: i64,
) -> PolicyQuery<'static> {
    // Leak the id so the query can be 'static in tests.
    let capability_id: &'static CapabilityId = Box::leak(Box::new(cap()));
    PolicyQuery {
        capability_id,
        side_effect,
        trust_tier,
        principal,
        trigger,
        now_unix_ms,
    }
}

fn engine_with(rule: &PolicyRule) -> PolicyEngine {
    let mut engine = PolicyEngine::new();
    engine.set_rule(rule);
    engine
}

#[test]
fn destructive_allow_without_expiry_never_opens_scheduled_execution() {
    // Legacy rule shape: allow, no expiry, every trigger.
    let engine = engine_with(&PolicyRule::new(
        cap(),
        PrincipalKind::User,
        Decision::Allow,
    ));
    let scheduled = engine.evaluate(&query(
        SideEffect::Destructive,
        TrustTier::T0,
        PrincipalKind::User,
        TriggerSource::Schedule,
        NOW,
    ));
    assert_eq!(scheduled, Decision::Deny, "default matrix decides");
    // Manual use still follows the user's rule.
    let manual = engine.evaluate(&query(
        SideEffect::Destructive,
        TrustTier::T0,
        PrincipalKind::User,
        TriggerSource::Manual,
        NOW,
    ));
    assert_eq!(manual, Decision::Allow);
}

#[test]
fn expiring_destructive_allow_applies_until_expiry_then_falls_back() {
    let engine = engine_with(&PolicyRule::expiring_allow(
        cap(),
        PrincipalKind::User,
        NOW,
        30 * DAY_MS,
    ));
    let before = engine.evaluate(&query(
        SideEffect::Destructive,
        TrustTier::T0,
        PrincipalKind::User,
        TriggerSource::Schedule,
        NOW + 29 * DAY_MS,
    ));
    assert_eq!(before, Decision::Allow);
    let after = engine.evaluate(&query(
        SideEffect::Destructive,
        TrustTier::T0,
        PrincipalKind::User,
        TriggerSource::Schedule,
        NOW + 31 * DAY_MS,
    ));
    assert_eq!(after, Decision::Deny, "expired rule no longer applies");
}

#[test]
fn trigger_scope_limits_rule_to_listed_triggers() {
    let mut rule = PolicyRule::new(cap(), PrincipalKind::User, Decision::Allow);
    rule.triggers = Some(vec![TriggerSource::Manual]);
    let engine = engine_with(&rule);
    assert_eq!(
        engine.evaluate(&query(
            SideEffect::Write,
            TrustTier::T0,
            PrincipalKind::User,
            TriggerSource::Manual,
            NOW,
        )),
        Decision::Allow
    );
    assert_eq!(
        engine.evaluate(&query(
            SideEffect::Write,
            TrustTier::T0,
            PrincipalKind::User,
            TriggerSource::Schedule,
            NOW,
        )),
        Decision::Ask,
        "out-of-scope trigger falls back to the default matrix"
    );
}

#[test]
fn t3_provider_tightening_cannot_be_bypassed_by_stored_allow() {
    let engine = engine_with(&PolicyRule::expiring_allow(
        cap(),
        PrincipalKind::User,
        NOW,
        30 * DAY_MS,
    ));
    assert_eq!(
        engine.evaluate(&query(
            SideEffect::External,
            TrustTier::T3,
            PrincipalKind::User,
            TriggerSource::Manual,
            NOW,
        )),
        Decision::Ask,
        "unsigned provider is one step stricter even with a stored allow"
    );
    assert_eq!(
        engine.evaluate(&query(
            SideEffect::None,
            TrustTier::T3,
            PrincipalKind::User,
            TriggerSource::Manual,
            NOW,
        )),
        Decision::Allow,
        "pure computation is exempt from T3 tightening"
    );
}

#[test]
fn registration_rejects_non_manual_destructive_allow_without_double_confirm_and_expiry() {
    let bare = PolicyRule::new(cap(), PrincipalKind::User, Decision::Allow);
    assert!(
        validate_rule_registration(&bare, SideEffect::Destructive, false, NOW).is_err(),
        "no double confirmation, no expiry"
    );
    assert!(
        validate_rule_registration(&bare, SideEffect::Destructive, true, NOW).is_err(),
        "double confirmation alone is not enough without expiry"
    );
    let too_long = PolicyRule::expiring_allow(
        cap(),
        PrincipalKind::User,
        NOW,
        MAX_NON_MANUAL_ALLOW_MS + DAY_MS,
    );
    assert!(
        validate_rule_registration(&too_long, SideEffect::External, true, NOW).is_err(),
        "expiry beyond 90 days is rejected"
    );
    let valid = PolicyRule::expiring_allow(cap(), PrincipalKind::User, NOW, 90 * DAY_MS);
    assert!(
        validate_rule_registration(&valid, SideEffect::Destructive, true, NOW).is_ok(),
        "double-confirmed 90-day expiry registers"
    );
    // Manual-only scope needs neither.
    let mut manual_only = PolicyRule::new(cap(), PrincipalKind::User, Decision::Allow);
    manual_only.triggers = Some(vec![TriggerSource::Manual]);
    assert!(validate_rule_registration(&manual_only, SideEffect::Destructive, false, NOW).is_ok());
}

#[test]
fn future_created_allow_is_rejected_and_never_opens_non_manual() {
    // Created tomorrow, expiring 30 days after creation: the span
    // looks bounded, but a future creation time proves nothing.
    let mut rule =
        PolicyRule::expiring_allow(cap(), PrincipalKind::User, NOW + DAY_MS, 30 * DAY_MS);
    assert!(
        validate_rule_registration(&rule, SideEffect::External, true, NOW).is_err(),
        "future created_at is rejected at registration"
    );
    let engine = engine_with(&rule);
    assert_eq!(
        engine.evaluate(&query(
            SideEffect::External,
            TrustTier::T0,
            PrincipalKind::User,
            TriggerSource::Schedule,
            NOW,
        )),
        Decision::Ask,
        "stored future-dated allow fails closed for non-manual triggers"
    );
    // Even a manual-only rule may not be registered future-dated.
    rule.triggers = Some(vec![TriggerSource::Manual]);
    assert!(validate_rule_registration(&rule, SideEffect::External, false, NOW).is_err());
}

#[test]
fn extreme_timestamps_cannot_overflow_into_a_bounded_lifetime() {
    // created at i64::MIN, expiring at i64::MAX: unchecked
    // subtraction would overflow; checked arithmetic must reject.
    let mut rule = PolicyRule::new(cap(), PrincipalKind::User, Decision::Allow);
    rule.created_at_unix_ms = Some(i64::MIN);
    rule.expires_at_unix_ms = Some(i64::MAX);
    assert!(
        validate_rule_registration(&rule, SideEffect::Destructive, true, NOW).is_err(),
        "overflowing span is not a proven <=90-day expiry"
    );
    let engine = engine_with(&rule);
    assert_eq!(
        engine.evaluate(&query(
            SideEffect::Destructive,
            TrustTier::T0,
            PrincipalKind::User,
            TriggerSource::Schedule,
            NOW,
        )),
        Decision::Deny,
        "default matrix decides; the extreme rule never applies non-manually"
    );
    // Expiry before creation is malformed for any decision.
    let mut backwards = PolicyRule::new(cap(), PrincipalKind::User, Decision::Deny);
    backwards.created_at_unix_ms = Some(NOW);
    backwards.expires_at_unix_ms = Some(NOW - DAY_MS);
    assert!(validate_rule_registration(&backwards, SideEffect::Read, false, NOW).is_err());
}
