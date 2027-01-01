//! Process-host and sandbox integration tests. Linux-only: they assert
//! real Landlock enforcement, which only exists there. Other platforms
//! assert the fail-closed stub instead (see the Windows test).
#![cfg(target_os = "linux")]
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::path::{Path, PathBuf};
use std::time::Duration;

use veytron_cli::host::{
    GrantSet, HostError, NetworkGrant, PathGrant, ProviderHost, ProviderSpec, SandboxLevel,
    SandboxSpec, kill_process_tree, spawn_sandboxed,
};

fn helper_exe() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_veytron"))
}

fn python() -> String {
    std::env::var("VEYTRON_TEST_PYTHON").unwrap_or_else(|_| "/usr/bin/python3".to_owned())
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "veytron-host-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

async fn run_sandboxed(
    spec: &SandboxSpec,
    argv: &[String],
) -> (std::process::ExitStatus, String, String) {
    let child = spawn_sandboxed(&helper_exe(), spec, argv, None).unwrap();
    let output = child.wait_with_output().await.unwrap();
    (
        output.status,
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

#[tokio::test]
async fn sandbox_granted_file_readable_ungranted_denied() {
    let base = temp_dir("cat");
    let granted = base.join("granted");
    let secret_dir = base.join("secret");
    std::fs::create_dir_all(&granted).unwrap();
    std::fs::create_dir_all(&secret_dir).unwrap();
    std::fs::write(granted.join("ok.txt"), "granted-content").unwrap();
    std::fs::write(secret_dir.join("secret.txt"), "secret-content").unwrap();

    let mut spec = SandboxSpec::new(base.join("data"));
    spec.grants.paths.push(PathGrant {
        path: granted.clone(),
        write: false,
    });

    let (status, stdout, _stderr) = run_sandboxed(
        &spec,
        &[
            "/bin/cat".to_owned(),
            granted.join("ok.txt").to_string_lossy().into_owned(),
        ],
    )
    .await;
    assert!(status.success(), "granted cat failed: {status}");
    assert!(stdout.contains("granted-content"));

    let (status, stdout, stderr) = run_sandboxed(
        &spec,
        &[
            "/bin/cat".to_owned(),
            secret_dir.join("secret.txt").to_string_lossy().into_owned(),
        ],
    )
    .await;
    assert!(!status.success(), "ungranted cat unexpectedly succeeded");
    assert!(!stdout.contains("secret-content"));
    assert!(
        stderr.contains("VEYTRON_SANDBOX_REPORT"),
        "helper report missing: {stderr}"
    );
    assert!(stderr.contains("\"level\":\"enforced\""), "{stderr}");

    // Read grant does not imply write; the data dir is writable.
    let (status, _, _) = run_sandboxed(
        &spec,
        &[
            "/bin/sh".to_owned(),
            "-c".to_owned(),
            format!("echo x > {}/new.txt", granted.display()),
        ],
    )
    .await;
    assert!(!status.success(), "write into read-only grant succeeded");
    let (status, stdout, _) = run_sandboxed(
        &spec,
        &[
            "/bin/sh".to_owned(),
            "-c".to_owned(),
            "echo data-write > out.txt && cat out.txt && pwd".to_owned(),
        ],
    )
    .await;
    assert!(status.success());
    assert!(stdout.contains("data-write"));
    assert!(
        stdout.contains(&base.join("data").to_string_lossy().into_owned()),
        "cwd is not the data dir: {stdout}"
    );
    let _ = std::fs::remove_dir_all(&base);
}

#[tokio::test]
async fn sandbox_env_is_allowlist_only() {
    let base = temp_dir("env");
    let spec = SandboxSpec::new(base.join("data"));
    let (status, stdout, _) = run_sandboxed(&spec, &["/usr/bin/env".to_owned()]).await;
    assert!(status.success());
    let keys: Vec<&str> = stdout
        .lines()
        .filter_map(|line| line.split('=').next())
        .collect();
    assert!(keys.contains(&"PATH"), "env: {stdout}");
    assert!(keys.contains(&"LANG"), "env: {stdout}");
    for key in &keys {
        assert!(
            ["PATH", "LANG"].contains(key),
            "unexpected env var leaked into sandbox: {key} ({stdout})"
        );
    }
    let _ = std::fs::remove_dir_all(&base);
}

#[tokio::test]
async fn sandbox_network_denied_without_grant() {
    let base = temp_dir("net");
    let spec = SandboxSpec::new(base.join("data"));
    // Even loopback connect and bind are denied with no network grant.
    let script = "import socket,sys\n\
        s=socket.socket()\n\
        try:\n\
        \x20   s.connect(('127.0.0.1', 9))\n\
        \x20   print('connect-allowed')\n\
        except PermissionError:\n\
        \x20   print('connect-denied')\n\
        t=socket.socket()\n\
        try:\n\
        \x20   t.bind(('127.0.0.1', 0))\n\
        \x20   print('bind-allowed')\n\
        except PermissionError:\n\
        \x20   print('bind-denied')\n";
    let (status, stdout, stderr) =
        run_sandboxed(&spec, &[python(), "-c".to_owned(), script.to_owned()]).await;
    assert!(status.success(), "python failed: {stderr}");
    assert!(stdout.contains("connect-denied"), "{stdout}");
    assert!(stdout.contains("bind-denied"), "{stdout}");
    let _ = std::fs::remove_dir_all(&base);
}

#[tokio::test]
async fn process_tree_kill_leaves_no_orphans() {
    let base = temp_dir("tree");
    let data = base.join("data");
    let spec = SandboxSpec::new(data.clone());
    let mut child = spawn_sandboxed(
        &helper_exe(),
        &spec,
        &[
            "/bin/sh".to_owned(),
            "-c".to_owned(),
            "sleep 60 & echo $! > child.pid; wait".to_owned(),
        ],
        None,
    )
    .unwrap();
    let pid_file = data.join("child.pid");
    let mut grandchild = 0u32;
    for _ in 0..100 {
        if let Ok(text) = std::fs::read_to_string(&pid_file)
            && let Ok(pid) = text.trim().parse::<u32>()
        {
            grandchild = pid;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(grandchild > 0, "grandchild pid never appeared");
    assert!(Path::new(&format!("/proc/{grandchild}")).exists());
    kill_process_tree(child.id().unwrap(), true);
    let _ = child.wait().await;
    let mut gone = false;
    for _ in 0..100 {
        if !Path::new(&format!("/proc/{grandchild}")).exists() {
            gone = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(gone, "grandchild {grandchild} survived tree kill");
    let _ = std::fs::remove_dir_all(&base);
}

const PROVIDER_SCRIPT: &str = r#"
import json, os, struct, sys, time

mode = sys.argv[1] if len(sys.argv) > 1 else "normal"
inp, out = sys.stdin.buffer, sys.stdout.buffer

def read_msg():
    head = inp.read(4)
    if len(head) < 4:
        return None
    (length,) = struct.unpack(">I", head)
    return json.loads(inp.read(length))

def send(msg):
    body = json.dumps(msg).encode()
    out.write(struct.pack(">I", len(body)) + body)
    out.flush()

pending_sleep = None
while True:
    msg = read_msg()
    if msg is None:
        break
    kind = msg["type"]
    reply = {
        "message_id": "00000000-0000-7000-8000-000000000001",
        "request_id": msg.get("request_id"),
        "correlation_id": msg.get("correlation_id", "x"),
    }
    if kind == "hello":
        reply["type"] = "hello_ack"
        reply["payload"] = {
            "protocol_versions": ["1.0"],
            "provider_id": "wrong-id" if mode == "wrong-id" else msg["payload"]["provider_id"],
        }
        send(reply)
    elif kind == "describe":
        reply["type"] = "describe_result"
        reply["payload"] = {"capabilities": ["echo", "crash.now", "env.dump", "sleep", "spam.stderr"]}
        send(reply)
    elif kind == "invoke":
        cap = msg["payload"]["capability_id"]
        if cap == "crash.now":
            os._exit(3)
        elif cap == "env.dump":
            reply["type"] = "invoke_result"
            reply["payload"] = {"output": {"env": dict(os.environ), "cwd": os.getcwd()}}
            send(reply)
        elif cap == "spam.stderr":
            sys.stderr.write("x" * 200000 + "\n")
            sys.stderr.flush()
            reply["type"] = "invoke_result"
            reply["payload"] = {"output": {"done": True}}
            send(reply)
        elif cap == "sleep":
            pending_sleep = msg
            continue
        else:
            reply["type"] = "invoke_result"
            reply["payload"] = {"output": {"echo": msg["payload"].get("input")}}
            send(reply)
    elif kind == "cancel":
        if pending_sleep is not None:
            reply["type"] = "invoke_result"
            reply["request_id"] = pending_sleep.get("request_id")
            reply["payload"] = {"error": {"kind": "cancelled", "message": "cancelled by host"}}
            send(reply)
            pending_sleep = None
    elif kind == "shutdown":
        break
"#;

fn provider_spec(base: &Path, mode: &str) -> ProviderSpec {
    let package = base.join("package");
    std::fs::create_dir_all(&package).unwrap();
    let script = package.join("provider.py");
    std::fs::write(&script, PROVIDER_SCRIPT).unwrap();
    let mut spec = ProviderSpec::new(
        "test-provider".to_owned(),
        vec![
            python(),
            script.to_string_lossy().into_owned(),
            mode.to_owned(),
        ],
        base.join("data"),
        helper_exe(),
    );
    spec.sandbox.package_dir = Some(package);
    spec.handshake_timeout = Duration::from_secs(5);
    spec.shutdown_drain = Duration::from_secs(2);
    spec
}

#[tokio::test]
async fn provider_handshake_invoke_cancel_and_crash_contained() {
    let base = temp_dir("provider");
    let host = ProviderHost::start(provider_spec(&base, "normal"))
        .await
        .unwrap();
    assert_eq!(host.negotiated_version(), "1.0");
    assert_eq!(host.sandbox_report().level, SandboxLevel::Enforced);
    assert!(
        host.describe_result()["capabilities"]
            .as_array()
            .is_some_and(|caps| caps.len() == 5)
    );

    let output = host
        .invoke(
            "echo",
            serde_json::json!({"hello": "world"}),
            Duration::from_secs(5),
        )
        .await
        .unwrap();
    assert_eq!(output["echo"]["hello"], "world");

    let output = host
        .invoke("env.dump", serde_json::json!({}), Duration::from_secs(5))
        .await
        .unwrap();
    let env = output["env"].as_object().unwrap();
    for key in env.keys() {
        assert!(
            ["PATH", "LANG"].contains(&key.as_str()),
            "env leaked into provider: {key}"
        );
    }
    assert_eq!(
        output["cwd"].as_str().unwrap(),
        base.join("data").canonicalize().unwrap().to_string_lossy()
    );

    // Cancel an in-flight sleep invocation.
    let host = std::sync::Arc::new(host);
    let request_id = uuid::Uuid::now_v7();
    let sleeping = {
        let host = std::sync::Arc::clone(&host);
        tokio::spawn(async move {
            host.invoke_with_id(
                request_id,
                "sleep",
                serde_json::json!({}),
                Duration::from_secs(10),
            )
            .await
        })
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    host.cancel(request_id).await.unwrap();
    let cancelled = sleeping.await.unwrap();
    assert!(
        matches!(&cancelled, Err(HostError::Provider { kind, .. }) if kind == "cancelled"),
        "expected cancelled provider error, got {cancelled:?}"
    );

    // Crash is contained: structured error, host survives, later calls
    // fail fast instead of hanging.
    let crashed = host
        .invoke("crash.now", serde_json::json!({}), Duration::from_secs(5))
        .await;
    assert!(
        matches!(crashed, Err(HostError::ProviderUnavailable(_))),
        "expected provider_unavailable, got {crashed:?}"
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!host.is_alive());
    let after = host
        .invoke("echo", serde_json::json!({}), Duration::from_secs(5))
        .await;
    assert!(matches!(after, Err(HostError::ProviderUnavailable(_))));
    let mut host = std::sync::Arc::try_unwrap(host)
        .map_err(|_| "host still shared")
        .unwrap();
    host.shutdown().await;
    let _ = std::fs::remove_dir_all(&base);
}

#[tokio::test]
async fn provider_wrong_id_handshake_rejected() {
    let base = temp_dir("wrongid");
    let result = ProviderHost::start(provider_spec(&base, "wrong-id")).await;
    assert!(
        matches!(result, Err(HostError::Protocol(_))),
        "expected protocol rejection, got {:?}",
        result.map(|_| "started")
    );
    let _ = std::fs::remove_dir_all(&base);
}

#[tokio::test]
async fn provider_stderr_is_capped() {
    let base = temp_dir("stderr");
    let mut host = ProviderHost::start(provider_spec(&base, "normal"))
        .await
        .unwrap();
    host.invoke("spam.stderr", serde_json::json!({}), Duration::from_secs(5))
        .await
        .unwrap();
    for _ in 0..50 {
        if host.stderr_dropped_bytes() > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(host.stderr_dropped_bytes() > 0, "stderr was not capped");
    assert!(host.stderr_tail().len() <= 64 * 1024);
    host.shutdown().await;
    let _ = std::fs::remove_dir_all(&base);
}

#[tokio::test]
async fn network_grant_gets_proxy_env_and_port() {
    let base = temp_dir("proxyenv");
    let mut spec = provider_spec(&base, "normal");
    spec.sandbox.grants = GrantSet {
        paths: Vec::new(),
        network: vec![NetworkGrant {
            domain: "example.com".to_owned(),
            port: 443,
            allow_localhost: false,
        }],
    };
    spec.sandbox.proxy_port = Some(9);
    spec.proxy_url = Some("http://127.0.0.1:9".to_owned());
    let mut host = ProviderHost::start(spec).await.unwrap();
    let output = host
        .invoke("env.dump", serde_json::json!({}), Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(output["env"]["HTTPS_PROXY"], "http://127.0.0.1:9");
    host.shutdown().await;
    let _ = std::fs::remove_dir_all(&base);
}

#[tokio::test]
async fn sandbox_connect_only_to_proxy_port() {
    use tokio::net::TcpListener;
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let proxy_port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { while let Ok((_stream, _)) = listener.accept().await {} });
    let base = temp_dir("proxyport");
    let mut spec = SandboxSpec::new(base.join("data"));
    spec.proxy_port = Some(proxy_port);
    let script = format!(
        "import socket\n\
         s=socket.socket(); s.settimeout(3)\n\
         try:\n\
         \x20   s.connect(('127.0.0.1', {proxy_port})); print('proxy-connect-ok')\n\
         except PermissionError:\n\
         \x20   print('proxy-connect-denied')\n\
         t=socket.socket(); t.settimeout(3)\n\
         try:\n\
         \x20   t.connect(('127.0.0.1', 9)); print('other-connect-ok')\n\
         except PermissionError:\n\
         \x20   print('other-connect-denied')\n\
         except OSError:\n\
         \x20   print('other-connect-refused')\n\
         u=socket.socket()\n\
         try:\n\
         \x20   u.bind(('127.0.0.1', 0)); print('bind-ok')\n\
         except PermissionError:\n\
         \x20   print('bind-denied')\n"
    );
    let (status, stdout, stderr) = run_sandboxed(&spec, &[python(), "-c".to_owned(), script]).await;
    assert!(status.success(), "python failed: {stderr}");
    assert!(stdout.contains("proxy-connect-ok"), "{stdout}");
    assert!(stdout.contains("other-connect-denied"), "{stdout}");
    assert!(stdout.contains("bind-denied"), "{stdout}");
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn doctor_probe_reports_enforced_and_helper_is_hidden() {
    let base = temp_dir("doctor");
    let report = veytron_cli::host::sandbox_report(&helper_exe(), &base.join("probe"));
    assert_eq!(report.level, SandboxLevel::Enforced, "{report:?}");
    assert!(report.primitives.iter().any(|p| p == "landlock-fs"));
    assert!(report.primitives.iter().any(|p| p == "landlock-net"));
    let help = std::process::Command::new(helper_exe())
        .arg("--help")
        .output()
        .unwrap();
    let help_text = String::from_utf8_lossy(&help.stdout);
    assert!(help_text.contains("doctor"), "{help_text}");
    assert!(
        !help_text.contains("__sandbox-exec"),
        "hidden helper leaked into help: {help_text}"
    );
    let _ = std::fs::remove_dir_all(&base);
}
