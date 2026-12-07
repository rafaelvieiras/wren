//! Manual check of the OS credential store.
//!
//! The unit tests use the file backend on purpose (CI runners have no keychain),
//! so the keychain path is verified by hand on a real desktop:
//!
//! ```text
//! cargo test -p wren-adapters --test keychain -- --ignored
//! ```

use wren_adapters::{Backend, SecretStore};

#[test]
#[ignore = "needs a running credential store (Secret Service, Keychain, or Credential Manager)"]
fn the_os_credential_store_round_trips_a_secret() {
    let store = SecretStore::new(std::env::temp_dir().join("wren-keychain-test-unused.json"));
    assert_eq!(
        store.backend(),
        Backend::Keychain,
        "no credential store answered — the app would fall back to secrets.json"
    );

    // A standalone service+account so the probe never collides with a provider.
    store.set("wren-selftest", Some("sk-round-trip")).unwrap();
    assert_eq!(
        store.get("wren-selftest").unwrap().as_deref(),
        Some("sk-round-trip")
    );
    store.set("wren-selftest", None).unwrap();
    assert_eq!(store.get("wren-selftest").unwrap(), None);
}
