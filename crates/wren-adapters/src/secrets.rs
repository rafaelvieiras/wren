//! Credential storage for provider API keys.
//!
//! `settings.json` is plain text, human readable, and gets copied around by
//! backup and sync tools — it must never hold a credential. Keys live in the
//! OS credential store instead: Keychain (macOS), Credential Manager (Windows),
//! Secret Service (Linux). Each provider gets one entry under the service `wren`
//! and the account `provider:<id>`, so deleting a provider's key is deleting one
//! entry and no key is ever keyed by its position in a list.
//!
//! When no credential store is reachable — a session without a D-Bus bus, a
//! container, a bare window manager with no gnome-keyring or KWallet — keys fall
//! back to `secrets.json` next to `settings.json`, created with mode `0600`.
//! That is weaker than the keychain on purpose: the alternative is a dictation
//! app that cannot store a key at all. The fallback holds nothing but the keys,
//! its permissions are locked down, and [the backend in use is logged at
//! startup](Backend) so the downgrade is never silent.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use wren_core::PortError;

/// Service name the OS credential store groups Wren's entries under.
const SERVICE: &str = "wren";

fn secret_err<E: std::fmt::Display>(e: E) -> PortError {
    PortError::Storage(e.to_string())
}

/// Where the keys actually ended up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    /// OS credential store — the intended home.
    Keychain,
    /// `secrets.json` with mode `0600`, used only when the keychain is absent.
    File,
}

impl Backend {
    /// Short label for logs and diagnostics. Never includes a key.
    pub fn as_str(self) -> &'static str {
        match self {
            Backend::Keychain => "system keychain",
            Backend::File => "secrets.json (mode 0600, keychain unavailable)",
        }
    }
}

/// Stores one secret per provider id. See the module docs for the policy.
#[derive(Debug)]
pub struct SecretStore {
    backend: Backend,
    /// Only used with [`Backend::File`]; kept for the keychain backend so a
    /// test or a caller can report where the fallback would go.
    path: PathBuf,
}

impl SecretStore {
    /// Picks the OS credential store when it is reachable, the file otherwise.
    ///
    /// The probe is the library's own initialization check: it tries to open the
    /// platform store once and caches the result, so this costs a single
    /// connection to the Secret Service on Linux and nothing on macOS/Windows.
    pub fn new(fallback_path: PathBuf) -> Self {
        let backend = if keyring::v1::Entry::store_status().is_ok() {
            Backend::Keychain
        } else {
            Backend::File
        };
        SecretStore {
            backend,
            path: fallback_path,
        }
    }

    /// File-backed store, never touching the OS credential store. Used by tests
    /// (runners have no keychain) and by callers that want a deterministic home.
    pub fn file_only(path: PathBuf) -> Self {
        SecretStore {
            backend: Backend::File,
            path,
        }
    }

    pub fn backend(&self) -> Backend {
        self.backend
    }

    /// Reads the key of `provider_id`. `None` = the provider has no stored key,
    /// which is a normal state (local servers without authentication).
    pub fn get(&self, provider_id: &str) -> Result<Option<String>, PortError> {
        match self.backend {
            Backend::Keychain => self.keychain_get(provider_id),
            Backend::File => Ok(self.read_map()?.get(provider_id).cloned()),
        }
    }

    /// Writes (or, with `None`, removes) the key of `provider_id`. An empty
    /// string counts as "no key": the UI sends `""` when the user clears the
    /// field, and storing an empty entry would make the app send an empty
    /// `Authorization` header.
    pub fn set(&self, provider_id: &str, secret: Option<&str>) -> Result<(), PortError> {
        let secret = secret.map(str::trim).filter(|s| !s.is_empty());
        match self.backend {
            Backend::Keychain => self.keychain_set(provider_id, secret),
            Backend::File => {
                let mut map = self.read_map()?;
                match secret {
                    Some(value) => {
                        map.insert(provider_id.to_string(), value.to_string());
                    }
                    None => {
                        map.remove(provider_id);
                    }
                }
                self.write_map(&map)
            }
        }
    }

    fn account(provider_id: &str) -> String {
        format!("provider:{provider_id}")
    }

    fn keychain_get(&self, provider_id: &str) -> Result<Option<String>, PortError> {
        let entry =
            keyring::v1::Entry::new(SERVICE, &Self::account(provider_id)).map_err(secret_err)?;
        match entry.get_password() {
            Ok(secret) => Ok(Some(secret)),
            // A provider that was never configured is not an error.
            Err(keyring::v1::Error::NoEntry) => Ok(None),
            Err(err) => Err(secret_err(err)),
        }
    }

    fn keychain_set(&self, provider_id: &str, secret: Option<&str>) -> Result<(), PortError> {
        let entry =
            keyring::v1::Entry::new(SERVICE, &Self::account(provider_id)).map_err(secret_err)?;
        let result = match secret {
            Some(value) => entry.set_password(value),
            None => entry.delete_credential(),
        };
        match result {
            Ok(()) => Ok(()),
            // Deleting a key that is not there is the state we wanted anyway.
            Err(keyring::v1::Error::NoEntry) => Ok(()),
            Err(err) => Err(secret_err(err)),
        }
    }

    fn read_map(&self) -> Result<BTreeMap<String, String>, PortError> {
        if !self.path.exists() {
            return Ok(BTreeMap::new());
        }
        let raw = fs::read_to_string(&self.path).map_err(secret_err)?;
        if raw.trim().is_empty() {
            return Ok(BTreeMap::new());
        }
        serde_json::from_str(&raw).map_err(secret_err)
    }

    fn write_map(&self, map: &BTreeMap<String, String>) -> Result<(), PortError> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent).map_err(secret_err)?;
        }
        let raw = serde_json::to_string_pretty(map).map_err(secret_err)?;
        write_private(&self.path, &raw)
    }
}

/// Writes `contents` to `path` readable only by the current user.
///
/// The file is opened with the mode set at creation time rather than chmod-ed
/// afterwards, so there is no window where the keys are world readable.
fn write_private(path: &std::path::Path, contents: &str) -> Result<(), PortError> {
    use std::io::Write;

    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path).map_err(secret_err)?;
    // An existing file keeps its old mode on truncate; tighten it explicitly.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(secret_err)?;
    }
    file.write_all(contents.as_bytes()).map_err(secret_err)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("wren-secrets-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir.join("secrets.json")
    }

    #[test]
    fn file_backend_round_trips_and_removes() {
        let path = temp_path("roundtrip");
        let store = SecretStore::file_only(path.clone());

        assert_eq!(store.get("groq").unwrap(), None);
        store.set("groq", Some("sk-123")).unwrap();
        assert_eq!(store.get("groq").unwrap().as_deref(), Some("sk-123"));
        store.set("groq", None).unwrap();
        assert_eq!(store.get("groq").unwrap(), None);
    }

    #[test]
    fn an_empty_secret_is_no_secret() {
        let path = temp_path("empty");
        let store = SecretStore::file_only(path.clone());
        store.set("groq", Some("sk-123")).unwrap();
        store.set("groq", Some("   ")).unwrap();
        assert_eq!(store.get("groq").unwrap(), None);
    }

    #[cfg(unix)]
    #[test]
    fn the_fallback_file_is_private() {
        use std::os::unix::fs::PermissionsExt;

        let path = temp_path("perms");
        let store = SecretStore::file_only(path.clone());
        store.set("groq", Some("sk-123")).unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
}
