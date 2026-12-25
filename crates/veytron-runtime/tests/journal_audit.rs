//! Integration tests.
use veytron_core::{
    CapabilityDescriptor, CapabilityId, DataClassification, Health, Idempotency, Lifecycle,
    ProviderId, SideEffect, Streaming, TrustTier,
};
use veytron_runtime::{
    AuditEntry, ExecutionState, GENESIS_HASH, ProviderOffer, Registry, verify_chain,
};

fn entry(seq: u64, prev: &str) -> AuditEntry {
    AuditEntry::new(
        seq,
        1000 + seq.cast_signed(),
        "execution.intent".into(),
        "corr".into(),
        "{}".into(),
        prev.into(),
    )
}

#[test]
fn audit_chain_verifies_and_detects_tamper() {
    let a = entry(1, GENESIS_HASH);
    let b = entry(2, &a.hash.clone());
    assert!(verify_chain(&[a.clone(), b.clone()]).is_ok());
    let mut tampered = b.clone();
    tampered.detail_json = "{\"evil\":true}".into();
    assert!(verify_chain(&[a, tampered]).is_err());
}

#[test]
fn unknown_recovery() {
    assert_eq!(ExecutionState::Intent.recovered(), ExecutionState::Unknown);
    assert_eq!(ExecutionState::Running.recovered(), ExecutionState::Unknown);
    assert_eq!(
        ExecutionState::Succeeded.recovered(),
        ExecutionState::Succeeded
    );
}

#[test]
fn registry_snapshot_versioned() {
    let mut registry = Registry::new();
    let descriptor = CapabilityDescriptor {
        id: CapabilityId::parse("file.text.read").unwrap(),
        version: "1.0.0".parse().unwrap(),
        title: "Read text file".into(),
        description: "Reads a text file".into(),
        input_schema: serde_json::json!({"type": "object"}),
        output_schema: serde_json::json!({"type": "object"}),
        side_effect: SideEffect::Read,
        idempotency: Idempotency::Idempotent,
        streaming: Streaming::None,
        errors: vec![],
        timeout_ms: 60_000,
        data_classification: DataClassification::Personal,
        deprecated: false,
        replaced_by: None,
    };
    descriptor.validate().unwrap();
    let v = registry
        .register(ProviderOffer {
            provider_id: ProviderId::new("files/native").unwrap(),
            descriptor,
            trust_tier: TrustTier::T1,
            lifecycle: Lifecycle::Ready,
            health: Health::Healthy,
        })
        .unwrap();
    assert_eq!(v, 1);
    let snapshot = registry.snapshot();
    assert_eq!(snapshot.version, 1);
    assert_eq!(snapshot.offer_count(), 1);
}
