//! OS keychain secret store (config-and-secrets §3): Windows
//! Credential Manager, macOS Keychain Services, Linux Secret Service
//! via the `keyring` crate. When no backend is usable (headless
//! Linux without a Secret Service, locked keychain) operations fail
//! as `secret_unavailable` — there is no plaintext-file or
//! environment-variable fallback for model API keys.

use veytron_runtime::{ModelError, SecretStore, SecretValue};

/// Keychain-backed secret store.
#[derive(Debug, Default)]
pub struct KeychainSecretStore;

impl KeychainSecretStore {
    fn entry(name: &str) -> Result<keyring::Entry, ModelError> {
        keyring::Entry::new("veytron", name).map_err(|_| {
            ModelError::SecretUnavailable("OS keychain is unavailable on this machine".into())
        })
    }
}

impl SecretStore for KeychainSecretStore {
    fn get(&self, entry: &str) -> Result<SecretValue, ModelError> {
        let password = Self::entry(entry)?.get_password().map_err(|error| {
            ModelError::SecretUnavailable(match error {
                keyring::Error::NoEntry => {
                    format!("no keychain entry {entry}; store the provider key first")
                }
                _ => "OS keychain entry could not be read (locked or unavailable)".into(),
            })
        })?;
        Ok(SecretValue::new(password.into_bytes()))
    }

    fn set(&self, entry: &str, value: &SecretValue) -> Result<(), ModelError> {
        Self::entry(entry)?
            .set_password(value.expose())
            .map_err(|_| {
                ModelError::SecretUnavailable(
                    "OS keychain entry could not be written (locked or unavailable)".into(),
                )
            })
    }

    fn delete(&self, entry: &str) -> Result<(), ModelError> {
        match Self::entry(entry)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(_) => Err(ModelError::SecretUnavailable(
                "OS keychain entry could not be deleted".into(),
            )),
        }
    }

    fn backend_name(&self) -> &'static str {
        if cfg!(target_os = "windows") {
            "Windows Credential Manager"
        } else if cfg!(target_os = "macos") {
            "macOS Keychain Services"
        } else {
            "Linux Secret Service (libsecret)"
        }
    }
}
