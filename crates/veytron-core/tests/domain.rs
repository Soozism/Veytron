//! Integration tests.
use veytron_core::{CapabilityId, Lifecycle, LifecycleEvent, PrincipalChain};

#[test]
fn capability_id_accepts_contract_examples() {
    for id in [
        "activity.session.read",
        "report.daily.generate",
        "file.text.read",
        "message.send",
        "agent.run",
        "llm.chat",
        "llm.vision",
    ] {
        assert!(CapabilityId::parse(id).is_ok(), "{id}");
    }
}

#[test]
fn capability_id_rejects_violations() {
    for id in [
        "read",
        "Activity.read",
        "activity..read",
        "activity.session.peek",
        "activity.session.read!",
        "1activity.read",
        "activity.read ",
    ] {
        assert!(CapabilityId::parse(id).is_err(), "{id}");
    }
}

#[test]
fn reserved_namespaces_detected() {
    assert!(CapabilityId::parse("llm.chat").unwrap().is_reserved());
    assert!(CapabilityId::parse("agent.run").unwrap().is_reserved());
    assert!(!CapabilityId::parse("file.text.read").unwrap().is_reserved());
}

#[test]
fn lifecycle_transitions() {
    let s = Lifecycle::Stopped
        .transition(LifecycleEvent::Start)
        .unwrap();
    assert_eq!(s, Lifecycle::Starting);
    let s = s.transition(LifecycleEvent::HandshakeOk).unwrap();
    assert_eq!(s, Lifecycle::Ready);
    assert!(s.transition(LifecycleEvent::HandshakeOk).is_err());
    let s = s.transition(LifecycleEvent::Stop).unwrap();
    assert_eq!(
        s.transition(LifecycleEvent::StoppedAck).unwrap(),
        Lifecycle::Stopped
    );
}

#[test]
fn delegation_cycle_and_depth() {
    use veytron_core::{Principal, PrincipalKind};
    let mut chain = PrincipalChain::root();
    assert!(!chain.would_cycle_or_exceed("main"));
    for id in ["main", "sub", "leaf"] {
        chain.principals.push(Principal {
            kind: PrincipalKind::Agent,
            id: id.into(),
        });
    }
    assert!(chain.would_cycle_or_exceed("main"));
    assert!(chain.would_cycle_or_exceed("other")); // depth cap 3
}
