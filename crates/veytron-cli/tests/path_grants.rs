#![allow(clippy::expect_used, clippy::unwrap_used)]

//! Manual path-grant gate: interactive terminal + confirmation +
//! OS re-authentication for adding, caps on root/home/`~/.ssh`/
//! Veytron's data dir, normalized removal, and explicit errors for
//! removing a grant that does not exist. Registration creates no
//! grant (asserted in `automation_e2e`); this manual gate is the
//! only way a grant comes to exist.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use veytron_cli::app::{
    path_grant_add_with_reauth, path_grant_list, path_grant_remove_interactive,
};
use veytron_runtime::{AgentError, ReauthProof, Reauthenticator};

struct FakeReauth {
    allow: bool,
    prompts: AtomicUsize,
}

impl FakeReauth {
    fn allowing() -> Arc<Self> {
        Arc::new(Self {
            allow: true,
            prompts: AtomicUsize::new(0),
        })
    }
    fn denying() -> Arc<Self> {
        Arc::new(Self {
            allow: false,
            prompts: AtomicUsize::new(0),
        })
    }
}

impl Reauthenticator for FakeReauth {
    fn method_name(&self) -> &'static str {
        "fake"
    }
    fn reauthenticate(&self, _reason: &str) -> Result<ReauthProof, AgentError> {
        self.prompts.fetch_add(1, Ordering::SeqCst);
        if self.allow {
            Ok(ReauthProof {
                method: "fake".to_owned(),
                verified_at_ms: 0,
            })
        } else {
            Err(AgentError::ReauthRequired(
                "fake: verification denied".to_owned(),
            ))
        }
    }
}

fn temp_db(name: &str) -> (PathBuf, PathBuf) {
    let dir = std::env::temp_dir().join(format!("veytron-grants-{name}-{}", uuid::Uuid::now_v7()));
    let data = dir.join("data");
    std::fs::create_dir_all(&data).unwrap();
    (dir, data.join("veytron.db"))
}

fn add(
    db: &Path,
    path: &Path,
    confirmed: bool,
    interactive: bool,
    reauth: &Arc<FakeReauth>,
) -> Result<u64, veytron_cli::app::AppError> {
    path_grant_add_with_reauth(
        db,
        path,
        true,
        confirmed,
        interactive,
        &(Arc::clone(reauth) as Arc<dyn Reauthenticator>),
    )
}

#[test]
fn path_grant_add_gate_requires_interactive_confirm_and_reauth() {
    let (dir, db) = temp_db("gate");
    let reports = dir.join("reports");
    std::fs::create_dir_all(&reports).unwrap();

    // Non-interactive: refused, no OS prompt, nothing persisted.
    let reauth = FakeReauth::allowing();
    assert!(add(&db, &reports, true, false, &reauth).is_err());
    assert_eq!(reauth.prompts.load(Ordering::SeqCst), 0);
    assert_eq!(path_grant_list(&db).unwrap().len(), 0);

    // Interactive but unconfirmed: refused, still no prompt.
    assert!(add(&db, &reports, false, true, &reauth).is_err());
    assert_eq!(reauth.prompts.load(Ordering::SeqCst), 0);
    assert_eq!(path_grant_list(&db).unwrap().len(), 0);

    // Confirmed but OS re-authentication denied: refused.
    let denying = FakeReauth::denying();
    assert!(add(&db, &reports, true, true, &denying).is_err());
    assert_eq!(denying.prompts.load(Ordering::SeqCst), 1);
    assert_eq!(path_grant_list(&db).unwrap().len(), 0);

    // Interactive + confirmed + verified: grant persists (with a
    // trailing slash in the request, stored normalized).
    let slashed = PathBuf::from(format!("{}/", reports.display()));
    add(&db, &slashed, true, true, &reauth).unwrap();
    let grants = path_grant_list(&db).unwrap();
    assert_eq!(grants.len(), 1);
    assert_eq!(grants[0].path, reports);
    assert!(grants[0].write);
}

#[test]
fn path_grant_add_refuses_root_home_ssh_and_data_dir() {
    let (dir, db) = temp_db("caps");
    let reauth = FakeReauth::allowing();
    let home = std::env::home_dir().expect("home dir in test env");
    let data_dir = db.parent().unwrap().to_path_buf();
    for refused in [
        PathBuf::from("/"),
        home.clone(),
        home.join(".ssh"),
        home.join(".ssh").join("id_ed25519"),
        data_dir.clone(),
        dir.clone(), // ancestor of the store
    ] {
        let error = add(&db, &refused, true, true, &reauth)
            .expect_err(&format!("{} must be refused", refused.display()));
        assert!(
            error.to_string().contains("refused"),
            "{}: error must say refused, got {error}",
            refused.display()
        );
    }
    // Refused before any OS prompt; nothing persisted.
    assert_eq!(reauth.prompts.load(Ordering::SeqCst), 0);
    assert_eq!(path_grant_list(&db).unwrap().len(), 0);

    // A narrow subdirectory outside the data dir is grantable.
    let reports = dir.join("reports");
    std::fs::create_dir_all(&reports).unwrap();
    add(&db, &reports, true, true, &reauth).unwrap();
    assert_eq!(path_grant_list(&db).unwrap().len(), 1);
}

#[test]
fn path_grant_remove_gate_normalization_and_missing_grant_error() {
    let (dir, db) = temp_db("remove");
    let reports = dir.join("reports");
    std::fs::create_dir_all(&reports).unwrap();
    let reauth = FakeReauth::allowing();
    add(&db, &reports, true, true, &reauth).unwrap();

    // Removal gate: non-interactive and unconfirmed are refused,
    // grant stays.
    assert!(path_grant_remove_interactive(&db, &reports, true, false).is_err());
    assert!(path_grant_remove_interactive(&db, &reports, false, true).is_err());
    assert_eq!(path_grant_list(&db).unwrap().len(), 1);

    // Trailing slash names the same grant.
    let slashed = PathBuf::from(format!("{}/", reports.display()));
    assert!(path_grant_remove_interactive(&db, &slashed, true, true).unwrap());
    assert_eq!(path_grant_list(&db).unwrap().len(), 0);

    // Removing again is a clear error naming the path, not a
    // silent no-op success.
    let error = path_grant_remove_interactive(&db, &reports, true, true).unwrap_err();
    assert!(
        error.to_string().contains("no path grant recorded"),
        "missing grant must error clearly, got {error}"
    );
}
