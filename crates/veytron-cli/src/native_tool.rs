//! Native tool packages (#82): install with hash-tree and Ed25519
//! signature verification, persistent registration, and sandboxed
//! out-of-process execution through [`crate::host::ProviderHost`].
//!
//! Package layout (a directory):
//! - `veytron-tool.json` — manifest (id, version, entrypoint argv
//!   relative to the package root, capability declarations,
//!   requested path/network permissions, secret names).
//! - `SHA256SUMS` — `<hex>  <relative path>` for every other file
//!   except the signature; unlisted files and symlinks are refused.
//! - `signature.hex` — detached Ed25519 signature over the exact
//!   `SHA256SUMS` bytes. The public key is supplied by the user at
//!   install, pinned in the store, and re-verified on every load,
//!   so a tampered install tree never executes.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use veytron_core::{
    CapabilityDescriptor, CapabilityId, DataClassification, ErrorKind, Health, Idempotency,
    Lifecycle, ProviderId, SideEffect, Streaming, TrustTier,
};
use veytron_runtime::ProviderOffer;

use crate::app::AppError;
use crate::host::{GrantSet, NetworkGrant, PathGrant, ProviderHost, ProviderSpec, SandboxSpec};
use crate::store::{NativeToolRecord, Store};

/// Provider-id prefix for installed native tools.
pub const TOOL_PROVIDER_PREFIX: &str = "tool-";

const MAX_PACKAGE_FILES: usize = 2_000;
const MAX_PACKAGE_BYTES: u64 = 256 * 1024 * 1024;

/// One capability declaration inside the tool manifest.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolCapabilityDecl {
    /// Capability id.
    pub id: String,
    /// Input JSON Schema.
    pub input_schema: Value,
    /// Output JSON Schema.
    pub output_schema: Value,
    /// `none` | `read` | `write` | `destructive`.
    pub side_effect: String,
    /// `idempotent` | `non_idempotent`.
    pub idempotency: String,
}

/// `veytron-tool.json` manifest.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolPackageManifest {
    /// Stable tool id (lowercase, dot, dash; at most 64 chars).
    pub id: String,
    /// Display name.
    pub name: String,
    /// `SemVer` version string.
    pub version: String,
    /// Native protocol version, e.g. `1.0`.
    pub protocol: String,
    /// Entrypoint argv; first element is a path relative to the
    /// package root (no `..`, no absolute path).
    pub entrypoint: Vec<String>,
    /// Offered capabilities with schemas and declared effects.
    pub capabilities: Vec<ToolCapabilityDecl>,
    /// Requested read-only path grants (a ceiling, not a right).
    #[serde(default)]
    pub path_permissions: Vec<PathBuf>,
    /// Requested network grants as `host:port` (a ceiling).
    #[serde(default)]
    pub network_permissions: Vec<String>,
    /// Secret environment names delivered from the keychain.
    #[serde(default)]
    pub secrets: Vec<String>,
    /// Package license (required for public distribution).
    #[serde(default)]
    pub license: Option<String>,
}

fn invalid(message: impl Into<String>) -> AppError {
    AppError::InvalidInput(message.into())
}

fn validate_manifest(manifest: &ToolPackageManifest) -> Result<(), AppError> {
    let id_ok = !manifest.id.is_empty()
        && manifest.id.len() <= 64
        && manifest
            .id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '.' || c == '-');
    if !id_ok {
        return Err(invalid(format!("invalid tool id {:?}", manifest.id)));
    }
    if manifest.entrypoint.is_empty() {
        return Err(invalid("tool entrypoint must not be empty"));
    }
    let entry = Path::new(&manifest.entrypoint[0]);
    if entry.is_absolute()
        || entry
            .components()
            .any(|c| matches!(c, Component::ParentDir | Component::RootDir))
    {
        return Err(invalid(
            "tool entrypoint must be a relative path inside the package",
        ));
    }
    if manifest.capabilities.is_empty() {
        return Err(invalid("tool must declare at least one capability"));
    }
    for cap in &manifest.capabilities {
        CapabilityId::parse(&cap.id)
            .map_err(|error| invalid(format!("capability {}: {error}", cap.id)))?;
        parse_side_effect(&cap.side_effect)?;
        parse_idempotency(&cap.idempotency)?;
    }
    for grant in &manifest.network_permissions {
        parse_network_grant(grant)?;
    }
    Ok(())
}

fn parse_side_effect(text: &str) -> Result<SideEffect, AppError> {
    match text {
        "none" => Ok(SideEffect::None),
        "read" => Ok(SideEffect::Read),
        "write" => Ok(SideEffect::Write),
        "destructive" => Ok(SideEffect::Destructive),
        other => Err(invalid(format!(
            "side_effect {other:?} must be none|read|write|destructive (no guessed default)"
        ))),
    }
}

fn parse_idempotency(text: &str) -> Result<Idempotency, AppError> {
    match text {
        "idempotent" => Ok(Idempotency::Idempotent),
        "non_idempotent" => Ok(Idempotency::NonIdempotent),
        other => Err(invalid(format!(
            "idempotency {other:?} must be idempotent|non_idempotent (no guessed default)"
        ))),
    }
}

fn parse_network_grant(text: &str) -> Result<NetworkGrant, AppError> {
    let (host, port) = text
        .rsplit_once(':')
        .ok_or_else(|| invalid(format!("network permission {text:?} must be host:port")))?;
    let port: u16 = port
        .parse()
        .map_err(|_| invalid(format!("network permission {text:?} has no valid port")))?;
    if host.is_empty() {
        return Err(invalid(format!("network permission {text:?} has no host")));
    }
    Ok(NetworkGrant {
        domain: host.to_owned(),
        port,
        allow_localhost: false,
    })
}

fn collect_files(root: &Path) -> Result<BTreeMap<String, PathBuf>, AppError> {
    let mut files = BTreeMap::new();
    let mut stack = vec![root.to_path_buf()];
    let mut total_bytes: u64 = 0;
    while let Some(dir) = stack.pop() {
        let entries = std::fs::read_dir(&dir)
            .map_err(|error| invalid(format!("read package {}: {error}", dir.display())))?;
        for entry in entries {
            let entry = entry.map_err(|error| invalid(format!("package entry: {error}")))?;
            let path = entry.path();
            let meta = std::fs::symlink_metadata(&path)
                .map_err(|error| invalid(format!("package entry {}: {error}", path.display())))?;
            if meta.file_type().is_symlink() {
                return Err(invalid(format!(
                    "package contains a symlink: {}",
                    path.display()
                )));
            }
            if meta.is_dir() {
                stack.push(path);
            } else if meta.is_file() {
                total_bytes = total_bytes.saturating_add(meta.len());
                if total_bytes > MAX_PACKAGE_BYTES {
                    return Err(invalid("package exceeds the 256 MiB cap"));
                }
                let relative = path
                    .strip_prefix(root)
                    .map_err(|_| invalid("package path escapes its root"))?
                    .to_string_lossy()
                    .replace('\\', "/");
                files.insert(relative, path);
                if files.len() > MAX_PACKAGE_FILES {
                    return Err(invalid("package exceeds the 2000-file cap"));
                }
            }
        }
    }
    Ok(files)
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().fold(String::new(), |mut out, b| {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
        out
    })
}

fn decode_hex(text: &str) -> Option<Vec<u8>> {
    let text = text.trim();
    if !text.len().is_multiple_of(2) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).ok())
        .collect()
}

/// Verifies a package directory: manifest validity, complete
/// hash tree, and the Ed25519 signature over `SHA256SUMS` under
/// `public_key_hex`. Returns the manifest. Any mismatch refuses.
///
/// # Errors
/// [`AppError::InvalidInput`] describing the first violation.
pub fn verify_package(root: &Path, public_key_hex: &str) -> Result<ToolPackageManifest, AppError> {
    let files = collect_files(root)?;
    let manifest_path = files
        .get("veytron-tool.json")
        .ok_or_else(|| invalid("package has no veytron-tool.json"))?;
    let manifest_text = std::fs::read_to_string(manifest_path)
        .map_err(|error| invalid(format!("read manifest: {error}")))?;
    let manifest: ToolPackageManifest = serde_json::from_str(&manifest_text)
        .map_err(|error| invalid(format!("manifest is not valid: {error}")))?;
    validate_manifest(&manifest)?;
    if !files.contains_key(&manifest.entrypoint[0].replace('\\', "/")) {
        return Err(invalid(format!(
            "entrypoint {} is not in the package",
            manifest.entrypoint[0]
        )));
    }
    let sums_path = files
        .get("SHA256SUMS")
        .ok_or_else(|| invalid("package has no SHA256SUMS hash tree"))?;
    let sums_bytes =
        std::fs::read(sums_path).map_err(|error| invalid(format!("read SHA256SUMS: {error}")))?;
    let signature_path = files
        .get("signature.hex")
        .ok_or_else(|| invalid("package has no signature.hex"))?;
    let signature_text = std::fs::read_to_string(signature_path)
        .map_err(|error| invalid(format!("read signature: {error}")))?;
    let signature =
        decode_hex(&signature_text).ok_or_else(|| invalid("signature.hex is not hex"))?;
    let public_key = decode_hex(public_key_hex)
        .filter(|key| key.len() == 32)
        .ok_or_else(|| invalid("public key must be 32 bytes of hex"))?;
    ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, &public_key)
        .verify(&sums_bytes, &signature)
        .map_err(|_| invalid("package signature does not verify under the pinned public key"))?;

    let sums_text = String::from_utf8_lossy(&sums_bytes);
    let mut listed: BTreeMap<String, String> = BTreeMap::new();
    for line in sums_text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let (hash, path) = line
            .split_once("  ")
            .ok_or_else(|| invalid(format!("malformed SHA256SUMS line: {line}")))?;
        listed.insert(path.trim().to_owned(), hash.trim().to_owned());
    }
    for (relative, path) in &files {
        if relative == "SHA256SUMS" || relative == "signature.hex" {
            continue;
        }
        let expected = listed.get(relative).ok_or_else(|| {
            invalid(format!(
                "package file {relative} is not in the signed hash tree"
            ))
        })?;
        let bytes =
            std::fs::read(path).map_err(|error| invalid(format!("read {relative}: {error}")))?;
        if &sha256_hex(&bytes) != expected {
            return Err(invalid(format!(
                "hash mismatch for {relative}: package was modified after signing"
            )));
        }
    }
    for relative in listed.keys() {
        if !files.contains_key(relative) {
            return Err(invalid(format!(
                "signed hash tree lists missing file {relative}"
            )));
        }
    }
    Ok(manifest)
}

/// Registry offers for one installed native tool.
#[must_use]
pub fn tool_offers(record: &NativeToolRecord) -> Vec<ProviderOffer> {
    let Ok(manifest) = serde_json::from_str::<ToolPackageManifest>(&record.manifest_json) else {
        return Vec::new();
    };
    manifest
        .capabilities
        .iter()
        .filter_map(|cap| {
            let id = CapabilityId::parse(&cap.id).ok()?;
            Some(ProviderOffer {
                provider_id: ProviderId::new(format!("{TOOL_PROVIDER_PREFIX}{}", manifest.id))
                    .ok()?,
                descriptor: CapabilityDescriptor {
                    id,
                    version: semver::Version::parse(&manifest.version)
                        .unwrap_or_else(|_| semver::Version::new(1, 0, 0)),
                    title: format!("{} {}", manifest.name, cap.id),
                    description: format!(
                        "Native tool {} {} capability {}",
                        manifest.id, manifest.version, cap.id
                    ),
                    input_schema: cap.input_schema.clone(),
                    output_schema: cap.output_schema.clone(),
                    side_effect: parse_side_effect(&cap.side_effect).unwrap_or(SideEffect::Write),
                    idempotency: parse_idempotency(&cap.idempotency)
                        .unwrap_or(Idempotency::NonIdempotent),
                    streaming: Streaming::None,
                    errors: vec![
                        ErrorKind::InvalidInput,
                        ErrorKind::ProviderUnavailable,
                        ErrorKind::Internal,
                    ],
                    timeout_ms: 60_000,
                    data_classification: DataClassification::Personal,
                    deprecated: false,
                    replaced_by: None,
                },
                // Signed package, user-pinned key: T2. Reserved
                // capabilities still require first-party trust.
                trust_tier: TrustTier::T2,
                lifecycle: Lifecycle::Ready,
                health: Health::Healthy,
            })
        })
        .collect()
}

/// Installs a verified package: copy into
/// `<data>/tools/<id>/<version>`, make files read-only, register
/// persistently with audit. Caller gates confirm + reauth.
///
/// # Errors
/// [`AppError`] on verification, IO, or store failure; nothing is
/// registered on failure.
pub fn install_package(
    store: &mut Store,
    data_dir: &Path,
    package_dir: &Path,
    public_key_hex: &str,
) -> Result<Value, AppError> {
    let manifest = verify_package(package_dir, public_key_hex)?;
    let install_dir = data_dir
        .join("tools")
        .join(&manifest.id)
        .join(&manifest.version);
    if install_dir.exists() {
        return Err(invalid(format!(
            "tool {} {} is already installed; remove it first",
            manifest.id, manifest.version
        )));
    }
    let staging =
        data_dir
            .join("tools")
            .join(format!(".staging-{}-{}", manifest.id, std::process::id()));
    let _ = std::fs::remove_dir_all(&staging);
    let files = collect_files(package_dir)?;
    for (relative, source) in &files {
        let target = staging.join(relative);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| invalid(format!("stage package: {error}")))?;
        }
        std::fs::copy(source, &target)
            .map_err(|error| invalid(format!("stage {relative}: {error}")))?;
    }
    // Re-verify the staged copy before it becomes the install.
    verify_package(&staging, public_key_hex)?;
    if let Some(parent) = install_dir.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| invalid(format!("install dir: {error}")))?;
    }
    std::fs::rename(&staging, &install_dir)
        .map_err(|error| invalid(format!("activate install: {error}")))?;
    for (relative, _) in collect_files(&install_dir)? {
        let path = install_dir.join(&relative);
        if let Ok(meta) = std::fs::metadata(&path) {
            let mut permissions = meta.permissions();
            permissions.set_readonly(true);
            let _ = std::fs::set_permissions(&path, permissions);
        }
    }
    let record = NativeToolRecord {
        tool_id: manifest.id.clone(),
        version: manifest.version.clone(),
        install_dir: install_dir.clone(),
        public_key_hex: public_key_hex.to_owned(),
        manifest_json: serde_json::to_string(&manifest).unwrap_or_default(),
    };
    let detail = json!({
        "tool_id": manifest.id,
        "version": manifest.version,
        "capabilities": manifest.capabilities.iter().map(|c| &c.id).collect::<Vec<_>>(),
        "path_permissions": manifest.path_permissions,
        "network_permissions": manifest.network_permissions,
        "secrets": manifest.secrets,
    })
    .to_string();
    store.register_native_tool_with_audit(&record, &detail)?;
    Ok(json!({
        "installed": manifest.id,
        "version": manifest.version,
        "capabilities": manifest.capabilities.iter().map(|c| &c.id).collect::<Vec<_>>(),
    }))
}

/// Runs one capability of an installed tool out-of-process in the
/// sandbox, after re-verifying the installed tree. Network
/// permissions are honored only through the egress proxy; without
/// one the run refuses rather than silently granting egress.
///
/// # Errors
/// [`AppError`] on unknown tool, verification failure, or provider
/// failure.
pub async fn run_tool(
    record: &NativeToolRecord,
    data_dir: &Path,
    capability_id: &str,
    input: Value,
) -> Result<Value, AppError> {
    let tool_id = &record.tool_id;
    let manifest = verify_package(&record.install_dir, &record.public_key_hex)?;
    if !manifest.capabilities.iter().any(|c| c.id == capability_id) {
        return Err(invalid(format!(
            "tool {tool_id} does not offer {capability_id}"
        )));
    }
    let mut argv = manifest.entrypoint.clone();
    argv[0] = record
        .install_dir
        .join(&manifest.entrypoint[0])
        .to_string_lossy()
        .into_owned();
    let tool_data = data_dir.join("tool-data").join(tool_id);
    std::fs::create_dir_all(&tool_data)
        .map_err(|error| invalid(format!("tool data dir: {error}")))?;
    // The sandbox helper is this binary in production; tests point
    // it at the built `veytron` binary explicitly.
    let helper_exe = std::env::var_os("VEYTRON_HELPER_EXE").map_or_else(
        || std::env::current_exe().map_err(|error| invalid(format!("current exe: {error}"))),
        |path| Ok(PathBuf::from(path)),
    )?;
    let mut spec = ProviderSpec::new(
        format!("{TOOL_PROVIDER_PREFIX}{tool_id}"),
        argv,
        tool_data,
        helper_exe,
    );
    let mut sandbox = SandboxSpec::new(spec.sandbox.data_dir.clone());
    sandbox.provider_id = spec.provider_id.clone();
    sandbox.package_dir = Some(record.install_dir.clone());
    let network: Vec<NetworkGrant> = manifest
        .network_permissions
        .iter()
        .map(|grant| parse_network_grant(grant))
        .collect::<Result<_, _>>()?;
    let proxy = if network.is_empty() {
        None
    } else {
        Some(
            crate::egress::EgressProxy::start(GrantSet {
                paths: Vec::new(),
                network: network.clone(),
            })
            .await
            .map_err(|error| invalid(format!("egress proxy: {error}")))?,
        )
    };
    sandbox.grants = GrantSet {
        paths: manifest
            .path_permissions
            .iter()
            .map(|path| PathGrant {
                path: path.clone(),
                write: false,
            })
            .collect(),
        network,
    };
    // Secret delivery: values from the keychain, env only.
    let keychain = crate::keychain::KeychainSecretStore;
    for name in &manifest.secrets {
        let entry = format!("tool:{tool_id}:{name}");
        let value = veytron_runtime::SecretStore::get(&keychain, &entry).map_err(|_| {
            invalid(format!(
                "secret {name} for tool {tool_id} is not in the OS keychain (entry {entry})"
            ))
        })?;
        sandbox.env.push((name.clone(), value.expose().to_owned()));
    }
    spec.proxy_url = proxy.as_ref().map(crate::egress::EgressProxy::url);
    if let Some(proxy) = &proxy {
        sandbox.proxy_port = Some(proxy.addr().port());
    }
    spec.sandbox = sandbox;
    let mut host = ProviderHost::start(spec)
        .await
        .map_err(|error| AppError::Execution {
            kind: ErrorKind::ProviderUnavailable,
            message: error.to_string(),
        })?;
    let result = host
        .invoke(capability_id, input, Duration::from_secs(60))
        .await
        .map_err(|error| AppError::Execution {
            kind: ErrorKind::ProviderUnavailable,
            message: format!("{error}; provider stderr: {}", host.stderr_tail()),
        });
    host.shutdown().await;
    if let Some(proxy) = proxy {
        proxy.shutdown();
    }
    result
}
