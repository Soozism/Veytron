//! Windows `AppContainer` sandbox integration tests.
//!
//! These assert real confinement on a Windows machine: a granted
//! path is readable, an ungranted path is not, the network is
//! closed with no capability SIDs, and Job Object tree kill leaves
//! no orphan. The provider under test is a tiny helper compiled
//! with `rustc` at test time, so the suite needs no Python or
//! PowerShell inside the container and exercises the same binary
//! shape a real provider ships.
//!
//! File name note: this file replaced the former fail-closed stub
//! tests in place.
#![cfg(windows)]
#![allow(clippy::expect_used, clippy::unwrap_used, unsafe_code)]

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use veytron_cli::host::{
    GrantSet, HostError, NetworkGrant, PathGrant, SandboxLevel, SandboxSpec, kill_process_tree,
    sandbox_report, spawn_sandboxed,
};

const HELPER_SOURCE: &str = r#"
use std::io::Write;
use std::net::TcpStream;
use std::time::Duration;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("cat") => match std::fs::read(&args[2]) {
            Ok(bytes) => {
                std::io::stdout().write_all(&bytes).unwrap();
            }
            Err(error) => {
                eprintln!("cat denied: {error}");
                std::process::exit(3);
            }
        },
        Some("write") => match std::fs::write(&args[2], &args[3]) {
            Ok(()) => println!("wrote"),
            Err(error) => {
                eprintln!("write denied: {error}");
                std::process::exit(3);
            }
        },
        Some("connect") => {
            let addr: std::net::SocketAddr = args[2].parse().unwrap();
            match TcpStream::connect_timeout(&addr, Duration::from_secs(3)) {
                Ok(_) => println!("connected"),
                Err(error) => println!("connect-denied: {error}"),
            }
        }
        Some("env") => {
            for (key, value) in std::env::vars() {
                println!("{key}={value}");
            }
            println!("CWD={}", std::env::current_dir().unwrap().display());
        }
        Some("spawn-heartbeat") => {
            let exe = std::env::current_exe().unwrap();
            let mut child = std::process::Command::new(exe)
                .arg("heartbeat")
                .arg(&args[2])
                .spawn()
                .unwrap();
            std::fs::write("child.pid", child.id().to_string()).unwrap();
            let _ = child.wait();
        }
        Some("heartbeat") => loop {
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&args[2])
                .unwrap();
            writeln!(file, "beat").unwrap();
            drop(file);
            std::thread::sleep(Duration::from_millis(100));
        },
        Some("alloc") => {
            let mib: usize = args[2].parse().unwrap();
            let mut blocks: Vec<Vec<u8>> = Vec::new();
            for _ in 0..mib {
                let mut block = vec![0u8; 1024 * 1024];
                for page in block.iter_mut().step_by(4096) {
                    *page = 1;
                }
                blocks.push(block);
            }
            println!("allocated {} MiB", blocks.len());
        }
        Some("spawn-many") => {
            let exe = std::env::current_exe().unwrap();
            let mut children = Vec::new();
            for _ in 0..32 {
                match std::process::Command::new(&exe)
                    .arg("sleep")
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn()
                {
                    Ok(child) => children.push(child),
                    Err(_) => break,
                }
            }
            println!("spawned {}", children.len());
            for mut child in children {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
        Some("sleep") => std::thread::sleep(Duration::from_secs(60)),
        Some("exit") => std::process::exit(args[2].parse().unwrap()),
        _ => std::process::exit(2),
    }
}
"#;

fn helper_exe() -> &'static Path {
    static HELPER: OnceLock<PathBuf> = OnceLock::new();
    HELPER.get_or_init(|| {
        let dir = std::env::temp_dir().join(format!("veytron-win-helper-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let source = dir.join("helper.rs");
        let exe = dir.join("helper.exe");
        std::fs::write(&source, HELPER_SOURCE).unwrap();
        let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".to_owned());
        let status = std::process::Command::new(rustc)
            .arg("-O")
            .arg(&source)
            .arg("-o")
            .arg(&exe)
            .status()
            .expect("rustc must be on PATH to build the sandbox test helper");
        assert!(status.success(), "helper compile failed: {status}");
        exe
    })
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "veytron-win-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Spec whose package dir holds a copy of the helper, so the
/// entrypoint tree is granted read/execute like an installed
/// provider package.
fn spec_with_helper(base: &Path) -> (SandboxSpec, String) {
    let package = base.join("package");
    std::fs::create_dir_all(&package).unwrap();
    let exe = package.join("helper.exe");
    std::fs::copy(helper_exe(), &exe).unwrap();
    let mut spec = SandboxSpec::new(base.join("data"));
    spec.provider_id = "windows-test-provider".to_owned();
    spec.package_dir = Some(package);
    (spec, exe.to_string_lossy().into_owned())
}

async fn run(spec: &SandboxSpec, argv: &[String]) -> (std::process::ExitStatus, String, String) {
    let child = spawn_sandboxed(Path::new("veytron.exe"), spec, argv, None).unwrap();
    let report = child.sandbox_report().cloned();
    assert_eq!(
        report.as_ref().map(|report| report.level),
        Some(SandboxLevel::Enforced),
        "spawn report must measure AppContainer enforcement: {report:?}"
    );
    let output = child.wait_with_output().await.unwrap();
    (
        output.status,
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

#[tokio::test]
async fn granted_path_readable_ungranted_denied() {
    let base = temp_dir("cat");
    let granted = base.join("granted");
    let secret_dir = base.join("secret");
    std::fs::create_dir_all(&granted).unwrap();
    std::fs::create_dir_all(&secret_dir).unwrap();
    std::fs::write(granted.join("ok.txt"), "granted-content").unwrap();
    std::fs::write(secret_dir.join("secret.txt"), "secret-content").unwrap();

    let (mut spec, exe) = spec_with_helper(&base);
    spec.grants.paths.push(PathGrant {
        path: granted.clone(),
        write: false,
    });

    let (status, stdout, stderr) = run(
        &spec,
        &[
            exe.clone(),
            "cat".to_owned(),
            granted.join("ok.txt").to_string_lossy().into_owned(),
        ],
    )
    .await;
    assert!(status.success(), "granted cat failed: {status} {stderr}");
    assert!(stdout.contains("granted-content"), "{stdout}");

    let (status, stdout, _) = run(
        &spec,
        &[
            exe.clone(),
            "cat".to_owned(),
            secret_dir.join("secret.txt").to_string_lossy().into_owned(),
        ],
    )
    .await;
    assert!(!status.success(), "ungranted cat unexpectedly succeeded");
    assert!(!stdout.contains("secret-content"), "{stdout}");

    // Read grant does not imply write.
    let (status, _, _) = run(
        &spec,
        &[
            exe.clone(),
            "write".to_owned(),
            granted.join("new.txt").to_string_lossy().into_owned(),
            "x".to_owned(),
        ],
    )
    .await;
    assert!(!status.success(), "write into read-only grant succeeded");
    assert!(!granted.join("new.txt").exists());

    // The data dir is writable and is the working directory.
    let (status, stdout, stderr) = run(
        &spec,
        &[
            exe,
            "write".to_owned(),
            "out.txt".to_owned(),
            "data-write".to_owned(),
        ],
    )
    .await;
    assert!(status.success(), "data dir write failed: {stderr}");
    assert!(stdout.contains("wrote"), "{stdout}");
    assert_eq!(
        std::fs::read_to_string(base.join("data").join("out.txt")).unwrap(),
        "data-write"
    );
    let _ = std::fs::remove_dir_all(&base);
}

#[tokio::test]
async fn env_is_allowlist_only_and_cwd_is_data_dir() {
    // SAFETY: single-threaded test setup before any spawn; the
    // variable is removed again below.
    unsafe { std::env::set_var("VEYTRON_TEST_SECRET", "must-not-leak") };
    let base = temp_dir("env");
    let (spec, exe) = spec_with_helper(&base);
    let (status, stdout, stderr) = run(&spec, &[exe, "env".to_owned()]).await;
    // SAFETY: same as above.
    unsafe { std::env::remove_var("VEYTRON_TEST_SECRET") };
    assert!(status.success(), "env helper failed: {stderr}");
    assert!(!stdout.contains("must-not-leak"), "secret leaked: {stdout}");
    assert!(!stdout.contains("VEYTRON_TEST_SECRET"), "{stdout}");
    for line in stdout.lines() {
        let key = line.split('=').next().unwrap_or_default();
        assert!(
            [
                "PATH",
                "LANG",
                "SystemRoot",
                "windir",
                "TEMP",
                "TMP",
                "LOCALAPPDATA",
                "APPDATA",
                "USERPROFILE",
                "CWD",
            ]
            .contains(&key),
            "unexpected env var in sandbox: {key} ({stdout})"
        );
    }
    let data = base.join("data").canonicalize().unwrap();
    let data_text = data.to_string_lossy().replace(r"\\?\", "");
    assert!(
        stdout.contains(&format!("CWD={data_text}")),
        "cwd is not the data dir: {stdout}"
    );
    let _ = std::fs::remove_dir_all(&base);
}

#[tokio::test]
async fn network_denied_without_capabilities() {
    // A live loopback listener: without network isolation the
    // connect would succeed, so denial here is the AppContainer
    // capability boundary, not a refused port.
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();

    let base = temp_dir("net");
    let (spec, exe) = spec_with_helper(&base);
    let (status, stdout, stderr) = run(&spec, &[exe, "connect".to_owned(), addr.to_string()]).await;
    assert!(status.success(), "connect helper failed: {stderr}");
    assert!(stdout.contains("connect-denied"), "{stdout}");
    assert!(
        listener.accept().is_err(),
        "sandboxed provider reached the loopback listener"
    );
    let _ = std::fs::remove_dir_all(&base);
}

#[tokio::test]
async fn network_grant_fails_closed() {
    let base = temp_dir("netgrant");
    let (mut spec, exe) = spec_with_helper(&base);
    spec.grants = GrantSet {
        paths: Vec::new(),
        network: vec![NetworkGrant {
            domain: "example.com".to_owned(),
            port: 443,
            allow_localhost: false,
        }],
    };
    spec.proxy_port = Some(9);
    let result = spawn_sandboxed(
        Path::new("veytron.exe"),
        &spec,
        &[exe, "sleep".to_owned()],
        Some("http://127.0.0.1:9"),
    );
    assert!(
        matches!(result, Err(HostError::SandboxUnavailable(_))),
        "network grant must fail closed, got {:?}",
        result.map(|_| "spawned")
    );
    let _ = std::fs::remove_dir_all(&base);
}

#[tokio::test]
async fn process_tree_kill_leaves_no_orphans() {
    let base = temp_dir("tree");
    let (spec, exe) = spec_with_helper(&base);
    let heartbeat = base.join("data").join("heartbeat.log");
    let mut child = spawn_sandboxed(
        Path::new("veytron.exe"),
        &spec,
        &[
            exe,
            "spawn-heartbeat".to_owned(),
            heartbeat.to_string_lossy().into_owned(),
        ],
        None,
    )
    .unwrap();
    let pid = child.id().unwrap();
    // Wait until the grandchild is beating.
    let mut beating = false;
    for _ in 0..100 {
        if std::fs::metadata(&heartbeat).is_ok_and(|meta| meta.len() > 0) {
            beating = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(beating, "grandchild heartbeat never appeared");

    kill_process_tree(pid, true);
    let _ = child.wait().await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let settled = std::fs::metadata(&heartbeat).unwrap().len();
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert_eq!(
        std::fs::metadata(&heartbeat).unwrap().len(),
        settled,
        "grandchild survived Job Object tree kill"
    );
    let _ = std::fs::remove_dir_all(&base);
}

#[tokio::test]
async fn crash_is_contained_and_reported() {
    let base = temp_dir("crash");
    let (spec, exe) = spec_with_helper(&base);
    let (status, _, _) = run(&spec, &[exe, "exit".to_owned(), "3".to_owned()]).await;
    assert_eq!(status.code(), Some(3));
    let _ = std::fs::remove_dir_all(&base);
}

#[tokio::test]
async fn job_memory_limit_kills_allocator() {
    let base = temp_dir("memory");
    let (mut spec, exe) = spec_with_helper(&base);
    spec.limits.address_space_bytes = 256 * 1024 * 1024;
    let (status, stdout, _) = run(&spec, &[exe, "alloc".to_owned(), "512".to_owned()]).await;
    assert!(
        !status.success(),
        "allocator above the job memory limit succeeded: {stdout}"
    );
    assert!(!stdout.contains("allocated 512"), "{stdout}");
    let _ = std::fs::remove_dir_all(&base);
}

#[tokio::test]
async fn job_active_process_limit_caps_children() {
    let base = temp_dir("procs");
    let (spec, exe) = spec_with_helper(&base);
    let (status, stdout, stderr) = run(&spec, &[exe, "spawn-many".to_owned()]).await;
    assert!(status.success(), "spawn-many failed: {stderr}");
    let spawned: u32 = stdout
        .lines()
        .find_map(|line| line.strip_prefix("spawned "))
        .and_then(|count| count.trim().parse().ok())
        .unwrap_or_else(|| panic!("no spawned count in {stdout:?}"));
    // Default limit is 16 active processes including the provider
    // itself, so at most 15 children may exist at once.
    assert!(
        spawned <= 15,
        "spawned {spawned} children past the job limit"
    );
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn doctor_probe_reports_appcontainer() {
    let base = temp_dir("doctor");
    let report = sandbox_report(Path::new("veytron.exe"), &base.join("probe"));
    assert_eq!(report.level, SandboxLevel::Enforced, "{report:?}");
    assert!(
        report
            .primitives
            .iter()
            .any(|p| p == "appcontainer-profile"),
        "{report:?}"
    );
    assert!(
        report.primitives.iter().any(|p| p == "job-object"),
        "{report:?}"
    );
    let _ = std::fs::remove_dir_all(&base);
}
