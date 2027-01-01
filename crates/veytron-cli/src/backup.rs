//! Encrypted backup/restore (docs/05-data/backup-and-migration.md):
//! SQLite Backup API snapshot, manifest inside the authenticated
//! ciphertext, Argon2id key derivation, chunked ChaCha20-Poly1305
//! AEAD with per-chunk nonces. Secrets are never in a backup (they
//! live in the OS keychain, not the database).

use std::path::{Path, PathBuf};

use argon2::Argon2;
use chacha20poly1305::ChaCha20Poly1305;
use chacha20poly1305::aead::{Aead, KeyInit};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::app::AppError;
use crate::store::{Store, now_unix_ms};

const MAGIC: &[u8; 8] = b"VEYTRBK1";
const CHUNK: usize = 1024 * 1024;

fn invalid(message: impl Into<String>) -> AppError {
    AppError::InvalidInput(message.into())
}

fn derive_key(passphrase: &str, salt: &[u8; 16]) -> Result<[u8; 32], AppError> {
    let mut key = [0_u8; 32];
    Argon2::default()
        .hash_password_into(passphrase.as_bytes(), salt, &mut key)
        .map_err(|error| invalid(format!("key derivation failed: {error}")))?;
    Ok(key)
}

fn random_bytes<const N: usize>() -> Result<[u8; N], AppError> {
    let mut bytes = [0_u8; N];
    getrandom_fill(&mut bytes)?;
    Ok(bytes)
}

fn getrandom_fill(bytes: &mut [u8]) -> Result<(), AppError> {
    use std::io::Read as _;
    // OS randomness via /dev/urandom on unix; ring on all platforms.
    let rng = ring::rand::SystemRandom::new();
    ring::rand::SecureRandom::fill(&rng, bytes)
        .map_err(|_| invalid("OS randomness unavailable"))?;
    let _ = std::io::empty().read(&mut []);
    Ok(())
}

/// Creates an encrypted backup of the store database at `output`.
/// Returns the manifest (also embedded, authenticated, inside).
///
/// # Errors
/// [`AppError`] on snapshot, crypto, or IO failure.
pub fn create_backup(store: &Store, output: &Path, passphrase: &str) -> Result<Value, AppError> {
    if passphrase.chars().count() < 12 {
        return Err(invalid("backup passphrase must be at least 12 characters"));
    }
    let db_path = store
        .path()
        .ok_or_else(|| invalid("in-memory store cannot be backed up"))?;
    let snapshot_path = output.with_extension("snapshot.tmp");
    {
        let mut destination = rusqlite::Connection::open(&snapshot_path)
            .map_err(|error| invalid(format!("open snapshot: {error}")))?;
        let backup = rusqlite::backup::Backup::new(&store.conn, &mut destination)
            .map_err(|error| invalid(format!("backup init: {error}")))?;
        backup
            .run_to_completion(100, std::time::Duration::from_millis(10), None)
            .map_err(|error| invalid(format!("backup snapshot: {error}")))?;
    }
    let db_bytes = std::fs::read(&snapshot_path)
        .map_err(|error| invalid(format!("read snapshot: {error}")))?;
    let _ = std::fs::remove_file(&snapshot_path);
    let manifest = json!({
        "format": 1,
        "veytron_version": env!("CARGO_PKG_VERSION"),
        "schema_version": store.schema_version().map_err(|e| invalid(e.to_string()))?,
        "created_at_unix_ms": now_unix_ms(),
        "source_db": db_path.file_name().map(|n| n.to_string_lossy().into_owned()),
        "files": [{
            "name": "veytron.db",
            "sha256": hex::encode(Sha256::digest(&db_bytes)),
            "bytes": db_bytes.len(),
        }],
        "secrets_included": false,
    });
    let manifest_bytes = manifest.to_string().into_bytes();
    let mut plaintext = Vec::with_capacity(8 + manifest_bytes.len() + db_bytes.len());
    plaintext.extend_from_slice(&(manifest_bytes.len() as u64).to_be_bytes());
    plaintext.extend_from_slice(&manifest_bytes);
    plaintext.extend_from_slice(&db_bytes);

    let salt = random_bytes::<16>()?;
    let nonce_prefix = random_bytes::<8>()?;
    let key = derive_key(passphrase, &salt)?;
    let cipher = ChaCha20Poly1305::new(&key.into());
    let mut out = Vec::new();
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&salt);
    out.extend_from_slice(&nonce_prefix);
    for (index, chunk) in plaintext.chunks(CHUNK).enumerate() {
        let mut nonce = [0_u8; 12];
        nonce[..8].copy_from_slice(&nonce_prefix);
        nonce[8..].copy_from_slice(&u32::try_from(index).unwrap_or(u32::MAX).to_be_bytes());
        let sealed = cipher
            .encrypt((&nonce).into(), chunk)
            .map_err(|_| invalid("backup encryption failed"))?;
        out.extend_from_slice(
            &u32::try_from(sealed.len())
                .unwrap_or(u32::MAX)
                .to_be_bytes(),
        );
        out.extend_from_slice(&sealed);
    }
    if let Some(parent) = output.parent() {
        std::fs::create_dir_all(parent).map_err(|error| invalid(format!("backup dir: {error}")))?;
    }
    let temp = output.with_extension("tmp");
    std::fs::write(&temp, &out).map_err(|error| invalid(format!("write backup: {error}")))?;
    std::fs::rename(&temp, output).map_err(|error| invalid(format!("rename backup: {error}")))?;
    Ok(manifest)
}

/// Decrypts and verifies a backup without restoring: returns the
/// manifest. Wrong passphrase or any tamper refuses.
///
/// # Errors
/// [`AppError`] on format, decryption, or hash failure.
pub fn verify_backup(input: &Path, passphrase: &str) -> Result<Value, AppError> {
    let (manifest, _db) = decrypt_backup(input, passphrase)?;
    Ok(manifest)
}

fn decrypt_backup(input: &Path, passphrase: &str) -> Result<(Value, Vec<u8>), AppError> {
    let bytes = std::fs::read(input).map_err(|error| invalid(format!("read backup: {error}")))?;
    if bytes.len() < 8 + 16 + 8 || &bytes[..8] != MAGIC {
        return Err(invalid("not a Veytron backup file"));
    }
    let salt: [u8; 16] = bytes[8..24].try_into().map_err(|_| invalid("bad header"))?;
    let nonce_prefix = &bytes[24..32];
    let key = derive_key(passphrase, &salt)?;
    let cipher = ChaCha20Poly1305::new(&key.into());
    let mut offset = 32_usize;
    let mut index = 0_u32;
    let mut plaintext = Vec::new();
    while offset < bytes.len() {
        if offset + 4 > bytes.len() {
            return Err(invalid("backup is truncated"));
        }
        let len = u32::from_be_bytes(
            bytes[offset..offset + 4]
                .try_into()
                .map_err(|_| invalid("bad chunk"))?,
        ) as usize;
        offset += 4;
        if offset + len > bytes.len() {
            return Err(invalid("backup is truncated"));
        }
        let mut nonce = [0_u8; 12];
        nonce[..8].copy_from_slice(nonce_prefix);
        nonce[8..].copy_from_slice(&index.to_be_bytes());
        let chunk = cipher
            .decrypt((&nonce).into(), &bytes[offset..offset + len])
            .map_err(|_| invalid("backup decryption failed: wrong passphrase or tampered file"))?;
        plaintext.extend_from_slice(&chunk);
        offset += len;
        index += 1;
    }
    if plaintext.len() < 8 {
        return Err(invalid("backup plaintext is truncated"));
    }
    let manifest_len = usize::try_from(u64::from_be_bytes(
        plaintext[..8]
            .try_into()
            .map_err(|_| invalid("bad manifest"))?,
    ))
    .map_err(|_| invalid("bad manifest length"))?;
    if 8 + manifest_len > plaintext.len() {
        return Err(invalid("backup manifest is truncated"));
    }
    let manifest: Value = serde_json::from_slice(&plaintext[8..8 + manifest_len])
        .map_err(|error| invalid(format!("backup manifest invalid: {error}")))?;
    let db_bytes = plaintext[8 + manifest_len..].to_vec();
    let expected = manifest
        .pointer("/files/0/sha256")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid("backup manifest has no database hash"))?;
    if hex::encode(Sha256::digest(&db_bytes)) != expected {
        return Err(invalid("backup database hash mismatch"));
    }
    Ok((manifest, db_bytes))
}

/// Restores a verified backup over `data_dir/veytron.db`: current
/// database is first copied aside (pre-restore safety copy), the
/// restored database passes `integrity_check` in staging, then an
/// atomic rename activates it. Caller must stop the daemon first.
///
/// # Errors
/// [`AppError`] on verification or IO failure; current database is
/// untouched on failure before activation.
pub fn restore_backup(input: &Path, passphrase: &str, data_dir: &Path) -> Result<Value, AppError> {
    let (manifest, db_bytes) = decrypt_backup(input, passphrase)?;
    std::fs::create_dir_all(data_dir).map_err(|error| invalid(format!("data dir: {error}")))?;
    let staging = data_dir.join(".restore-staging.db");
    std::fs::write(&staging, &db_bytes)
        .map_err(|error| invalid(format!("write staging: {error}")))?;
    {
        let conn = rusqlite::Connection::open(&staging)
            .map_err(|error| invalid(format!("open staging: {error}")))?;
        let check: String = conn
            .query_row("PRAGMA integrity_check", [], |row| row.get(0))
            .map_err(|error| invalid(format!("integrity check: {error}")))?;
        if check != "ok" {
            let _ = std::fs::remove_file(&staging);
            return Err(invalid(format!(
                "restored database failed integrity_check: {check}"
            )));
        }
    }
    let target = data_dir.join("veytron.db");
    if target.exists() {
        let safety: PathBuf = data_dir.join(format!("veytron.db.pre-restore-{}", now_unix_ms()));
        std::fs::copy(&target, &safety)
            .map_err(|error| invalid(format!("pre-restore safety copy: {error}")))?;
    }
    for suffix in ["-wal", "-shm"] {
        let sidecar = data_dir.join(format!("veytron.db{suffix}"));
        if sidecar.exists() {
            let _ = std::fs::rename(
                &sidecar,
                data_dir.join(format!("veytron.db{suffix}.quarantine-{}", now_unix_ms())),
            );
        }
    }
    std::fs::rename(&staging, &target)
        .map_err(|error| invalid(format!("activate restored database: {error}")))?;
    Ok(manifest)
}
