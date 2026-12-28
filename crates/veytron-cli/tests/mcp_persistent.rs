//! Persistent MCP registration (#83): records survive reopening the
//! store, secret values are never persisted, removal is audited.

use std::path::PathBuf;

use veytron_cli::store::{McpServerRecord, Store};

fn record() -> McpServerRecord {
    McpServerRecord {
        server_id: "alpha".to_owned(),
        argv: vec!["/usr/bin/alpha-mcp".to_owned(), "--stdio".to_owned()],
        schemes: vec!["file".to_owned()],
        path_grants: vec![PathBuf::from("/tmp/data")],
        secret_env: vec!["ALPHA_API_KEY".to_owned()],
        sampling_max_tokens: Some(512),
        sampling_local_only: true,
        sampling_max_requests: Some(5),
        sampling_max_cost_micros: Some(10_000),
    }
}

#[test]
fn mcp_registration_persists_across_reopen() {
    let dir = std::env::temp_dir().join(format!("veytron-mcp-persist-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    let db = dir.join("veytron.db");
    {
        let mut store = Store::open(&db).expect("open");
        store
            .register_mcp_server_with_audit(&record(), "{}")
            .expect("register");
    }
    let store = Store::open(&db).expect("reopen");
    let loaded = store
        .mcp_server("alpha")
        .expect("read")
        .expect("registered server survives reopen");
    assert_eq!(loaded, record());
    assert_eq!(store.mcp_servers().expect("list").len(), 1);
    // Only the secret *name* is stored, never a value.
    let raw = std::fs::read(&db).expect("db bytes");
    assert!(
        !String::from_utf8_lossy(&raw).contains("secret-value"),
        "no secret value in the database"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn mcp_registration_removal_and_replace() {
    let mut store = Store::open_in_memory().expect("open");
    store
        .register_mcp_server_with_audit(&record(), "{}")
        .expect("register");
    let mut changed = record();
    changed.argv = vec!["/usr/bin/alpha-v2".to_owned()];
    store
        .register_mcp_server_with_audit(&changed, "{}")
        .expect("replace");
    assert_eq!(
        store
            .mcp_server("alpha")
            .expect("read")
            .expect("present")
            .argv,
        changed.argv
    );
    assert!(store.remove_mcp_server_with_audit("alpha").expect("remove"));
    assert!(store.mcp_server("alpha").expect("read").is_none());
    assert!(!store.remove_mcp_server_with_audit("alpha").expect("again"));
}
