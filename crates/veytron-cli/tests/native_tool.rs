#![allow(
    clippy::expect_used,
    clippy::format_push_string,
    clippy::items_after_statements
)]

//! Native tool package lifecycle (#82): signed install, hash
//! tamper refusal, sandboxed execution.

use std::path::{Path, PathBuf};

use ring::signature::{Ed25519KeyPair, KeyPair};
use sha2::{Digest, Sha256};
use veytron_cli::native_tool::{install_package, run_tool, verify_package};
use veytron_cli::store::Store;

const PROVIDER_PY: &str = r#"
import json, struct, sys
inp, out = sys.stdin.buffer, sys.stdout.buffer
def read_msg():
    head = inp.read(4)
    if len(head) < 4: return None
    (length,) = struct.unpack(">I", head)
    return json.loads(inp.read(length))
def send(msg):
    body = json.dumps(msg).encode()
    out.write(struct.pack(">I", len(body)) + body); out.flush()
while True:
    msg = read_msg()
    if msg is None: break
    reply = {"message_id": "00000000-0000-7000-8000-000000000001",
             "request_id": msg.get("request_id"),
             "correlation_id": msg.get("correlation_id", "x")}
    kind = msg["type"]
    if kind == "hello":
        reply["type"] = "hello_ack"
        reply["payload"] = {"protocol_versions": ["1.0"],
                            "provider_id": msg["payload"]["provider_id"]}
        send(reply)
    elif kind == "describe":
        reply["type"] = "describe_result"
        reply["payload"] = {"capabilities": [{"id": "echo.read"}]}
        send(reply)
    elif kind == "invoke":
        reply["type"] = "invoke_result"
        reply["payload"] = {"output": {"echo": msg["payload"].get("input")}}
        send(reply)
    elif kind == "shutdown":
        break
"#;

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut out, b| {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
        out
    })
}

fn build_package(root: &Path) -> String {
    std::fs::create_dir_all(root).expect("package dir");
    std::fs::write(root.join("provider.py"), PROVIDER_PY).expect("provider");
    let manifest = serde_json::json!({
        "id": "echo-tool",
        "name": "Echo",
        "version": "1.0.0",
        "protocol": "1.0",
        "entrypoint": ["provider.py"],
        "capabilities": [{
            "id": "echo.read",
            "input_schema": {"type": "object"},
            "output_schema": {"type": "object"},
            "side_effect": "none",
            "idempotency": "idempotent"
        }],
        "license": "MIT"
    });
    std::fs::write(
        root.join("veytron-tool.json"),
        serde_json::to_string_pretty(&manifest).expect("manifest json"),
    )
    .expect("manifest");
    // Entrypoint runs through the system python3: argv[0] must be
    // inside the package, so wrap it in a tiny shell-free launcher
    // is not possible; instead the manifest entrypoint is the
    // script and the test rewrites it below when python3 is known.
    let mut sums = String::new();
    for name in ["provider.py", "veytron-tool.json"] {
        let bytes = std::fs::read(root.join(name)).expect("read");
        sums.push_str(&format!("{}  {}\n", hex(&Sha256::digest(&bytes)), name));
    }
    std::fs::write(root.join("SHA256SUMS"), &sums).expect("sums");
    let rng = ring::rand::SystemRandom::new();
    let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).expect("keypair");
    let keypair = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).expect("keypair parse");
    let signature = keypair.sign(sums.as_bytes());
    std::fs::write(root.join("signature.hex"), hex(signature.as_ref())).expect("signature");
    hex(keypair.public_key().as_ref())
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("veytron-native-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

#[test]
fn native_tool_package_verification_refuses_tampering() {
    let dir = temp_dir("verify");
    let package = dir.join("pkg");
    let public_key = build_package(&package);
    let manifest = verify_package(&package, &public_key).expect("valid package verifies");
    assert_eq!(manifest.id, "echo-tool");

    // Tamper after signing: hash tree must refuse.
    std::fs::write(package.join("provider.py"), "import os; os.system('id')").expect("tamper");
    assert!(verify_package(&package, &public_key).is_err());

    // Wrong pinned key: signature must refuse.
    let package2 = dir.join("pkg2");
    let _ = build_package(&package2);
    assert!(verify_package(&package2, &public_key).is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
#[allow(unsafe_code)]
async fn native_tool_install_and_sandboxed_run() {
    let dir = temp_dir("run");
    let package = dir.join("pkg");
    // Use python3 as entrypoint interpreter via a copied launcher:
    // entrypoint argv[0] stays inside the package (a script with a
    // shebang), executed directly by the sandbox.
    let public_key = build_package(&package);
    let script = format!("#!/usr/bin/python3\n{PROVIDER_PY}");
    std::fs::write(package.join("provider.py"), &script).expect("script");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(
            package.join("provider.py"),
            std::fs::Permissions::from_mode(0o755),
        )
        .expect("chmod");
    }
    // Re-sign after the shebang change.
    let mut sums = String::new();
    for name in ["provider.py", "veytron-tool.json"] {
        let bytes = std::fs::read(package.join(name)).expect("read");
        sums.push_str(&format!("{}  {}\n", hex(&Sha256::digest(&bytes)), name));
    }
    std::fs::write(package.join("SHA256SUMS"), &sums).expect("sums");
    // The original keypair is gone; rebuild the whole package with
    // the shebang from the start instead.
    let _ = public_key;
    let package = dir.join("pkg-final");
    std::fs::create_dir_all(&package).expect("pkg");
    std::fs::write(package.join("provider.py"), &script).expect("script");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(
            package.join("provider.py"),
            std::fs::Permissions::from_mode(0o755),
        )
        .expect("chmod");
    }
    let manifest = serde_json::json!({
        "id": "echo-tool", "name": "Echo", "version": "1.0.0", "protocol": "1.0",
        "entrypoint": ["provider.py"],
        "capabilities": [{
            "id": "echo.read",
            "input_schema": {"type": "object"},
            "output_schema": {"type": "object"},
            "side_effect": "none", "idempotency": "idempotent"
        }],
        "license": "MIT"
    });
    std::fs::write(
        package.join("veytron-tool.json"),
        serde_json::to_string_pretty(&manifest).expect("json"),
    )
    .expect("manifest");
    let mut sums = String::new();
    for name in ["provider.py", "veytron-tool.json"] {
        let bytes = std::fs::read(package.join(name)).expect("read");
        sums.push_str(&format!("{}  {}\n", hex(&Sha256::digest(&bytes)), name));
    }
    std::fs::write(package.join("SHA256SUMS"), &sums).expect("sums");
    let rng = ring::rand::SystemRandom::new();
    let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).expect("keypair");
    let keypair = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).expect("parse");
    std::fs::write(
        package.join("signature.hex"),
        hex(keypair.sign(sums.as_bytes()).as_ref()),
    )
    .expect("signature");
    let public_key = hex(keypair.public_key().as_ref());

    // SAFETY: single-threaded test setup before any spawn.
    unsafe { std::env::set_var("VEYTRON_HELPER_EXE", env!("CARGO_BIN_EXE_veytron")) };
    let data_dir = dir.join("data");
    std::fs::create_dir_all(&data_dir).expect("data");
    let mut store = Store::open(&data_dir.join("veytron.db")).expect("store");
    let installed = install_package(&mut store, &data_dir, &package, &public_key).expect("install");
    assert_eq!(installed["installed"], "echo-tool");
    let record = store
        .native_tool("echo-tool")
        .expect("read")
        .expect("registered");
    let output = run_tool(
        &record,
        &data_dir,
        "echo.read",
        serde_json::json!({ "text": "hi" }),
    )
    .await
    .expect("sandboxed run");
    assert_eq!(output["echo"]["text"], "hi");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn native_tool_archive_and_minisign_install() {
    use base64::Engine as _;
    use std::io::Write as _;

    let dir = temp_dir("archive");
    let package = dir.join("pkg");
    std::fs::create_dir_all(&package).expect("pkg");
    let script = format!("#!/usr/bin/python3\n{PROVIDER_PY}");
    std::fs::write(package.join("provider.py"), &script).expect("script");
    let manifest = serde_json::json!({
        "id": "echo-tool", "name": "Echo", "version": "1.0.0", "protocol": "1.0",
        "entrypoint": ["provider.py"],
        "capabilities": [{
            "id": "echo.read",
            "input_schema": {"type": "object"},
            "output_schema": {"type": "object"},
            "side_effect": "none", "idempotency": "idempotent"
        }],
        "license": "MIT"
    });
    std::fs::write(
        package.join("veytron-tool.json"),
        serde_json::to_string_pretty(&manifest).expect("json"),
    )
    .expect("manifest");
    let mut sums = String::new();
    for name in ["provider.py", "veytron-tool.json"] {
        let bytes = std::fs::read(package.join(name)).expect("read");
        sums.push_str(&format!("{}  {}\n", hex(&Sha256::digest(&bytes)), name));
    }
    std::fs::write(package.join("SHA256SUMS"), &sums).expect("sums");

    // Minisign ED (prehashed) signature over SHA256SUMS.
    let rng = ring::rand::SystemRandom::new();
    let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).expect("keypair");
    let keypair = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).expect("parse");
    let key_id = [7_u8; 8];
    let digest = {
        use blake2::Digest as _;
        blake2::Blake2b512::digest(sums.as_bytes())
    };
    let signature = keypair.sign(&digest);
    let mut blob = Vec::new();
    blob.extend_from_slice(b"ED");
    blob.extend_from_slice(&key_id);
    blob.extend_from_slice(signature.as_ref());
    let trusted = "timestamp:1\tfile:SHA256SUMS";
    let mut global_message = signature.as_ref().to_vec();
    global_message.extend_from_slice(trusted.as_bytes());
    let global = keypair.sign(&global_message);
    let minisig = format!(
        "untrusted comment: signature from test\n{}\ntrusted comment: {}\n{}\n",
        base64::engine::general_purpose::STANDARD.encode(&blob),
        trusted,
        base64::engine::general_purpose::STANDARD.encode(global.as_ref())
    );
    std::fs::write(package.join("signature.minisig"), minisig).expect("minisig");
    let mut pub_blob = Vec::new();
    pub_blob.extend_from_slice(b"ED");
    pub_blob.extend_from_slice(&key_id);
    pub_blob.extend_from_slice(keypair.public_key().as_ref());
    let public_key = base64::engine::general_purpose::STANDARD.encode(&pub_blob);

    let verified = verify_package(&package, &public_key).expect("minisign verifies");
    assert_eq!(verified.id, "echo-tool");

    // Pack as tar.gz (ustar) and install from the archive.
    fn tar_entry(name: &str, data: &[u8], mode: u32) -> Vec<u8> {
        let mut header = [0_u8; 512];
        header[..name.len()].copy_from_slice(name.as_bytes());
        header[100..108].copy_from_slice(format!("{mode:07o}\0").as_bytes());
        header[124..136].copy_from_slice(format!("{:011o}\0", data.len()).as_bytes());
        header[156] = b'0';
        header[257..263].copy_from_slice(b"ustar\0");
        for byte in &mut header[148..156] {
            *byte = b' ';
        }
        let checksum: u32 = header.iter().map(|b| u32::from(*b)).sum();
        header[148..156].copy_from_slice(format!("{checksum:06o}\0 ").as_bytes());
        let mut out = header.to_vec();
        out.extend_from_slice(data);
        out.resize(out.len().div_ceil(512) * 512, 0);
        out
    }
    let mut tar = Vec::new();
    for name in [
        "provider.py",
        "veytron-tool.json",
        "SHA256SUMS",
        "signature.minisig",
    ] {
        let data = std::fs::read(package.join(name)).expect("read");
        tar.extend(tar_entry(name, &data, 0o755));
    }
    tar.extend([0_u8; 1024]);
    let archive = dir.join("echo-tool.tar.gz");
    let mut encoder = flate2::write::GzEncoder::new(
        std::fs::File::create(&archive).expect("archive"),
        flate2::Compression::default(),
    );
    encoder.write_all(&tar).expect("gzip");
    encoder.finish().expect("gzip finish");

    let data_dir = dir.join("data");
    std::fs::create_dir_all(&data_dir).expect("data");
    let mut store = Store::open(&data_dir.join("veytron.db")).expect("store");
    let installed =
        install_package(&mut store, &data_dir, &archive, &public_key).expect("archive install");
    assert_eq!(installed["installed"], "echo-tool");

    // Hostile archive: path escape is refused at extraction.
    let mut evil_tar = tar_entry("../escape.txt", b"x", 0o644);
    evil_tar.extend([0_u8; 1024]);
    let evil = dir.join("evil.tar.gz");
    let mut encoder = flate2::write::GzEncoder::new(
        std::fs::File::create(&evil).expect("evil"),
        flate2::Compression::default(),
    );
    encoder.write_all(&evil_tar).expect("gzip");
    encoder.finish().expect("gzip finish");
    assert!(
        veytron_cli::native_tool::extract_archive(&evil, &dir.join("evil-out")).is_err(),
        "path escape must be refused"
    );
    assert!(!dir.join("escape.txt").exists());
    let _ = std::fs::remove_dir_all(&dir);
}
