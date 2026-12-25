//! Windows fail-closed stub: without `AppContainer` confinement, a
//! third-party provider must be refused rather than run unsandboxed.
#![cfg(windows)]

use std::path::PathBuf;

use veytron_cli::host::{HostError, SandboxLevel, SandboxSpec, sandbox_report, spawn_sandboxed};

#[test]
fn third_party_launch_fails_closed_on_windows() {
    let spec = SandboxSpec::new(std::env::temp_dir().join("veytron-windows-stub"));
    let result = spawn_sandboxed(
        &PathBuf::from("veytron.exe"),
        &spec,
        &["tool.exe".to_owned()],
        None,
    );
    assert!(
        matches!(result, Err(HostError::SandboxUnavailable(_))),
        "expected sandbox_unavailable, got {:?}",
        result.map(|_| "spawned")
    );
}

#[test]
fn doctor_report_labels_unavailable_on_windows() {
    let report = sandbox_report(
        &PathBuf::from("veytron.exe"),
        &std::env::temp_dir().join("veytron-windows-stub"),
    );
    assert_eq!(report.level, SandboxLevel::Unavailable);
    assert_ne!(report.degraded.len(), 0);
}
