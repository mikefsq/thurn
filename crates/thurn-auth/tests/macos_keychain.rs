#![cfg(target_os = "macos")]

use thurn_auth::secrets;

#[test]
#[ignore = "requires explicit Keychain access on a disposable macOS runner"]
fn keychain_round_trip() -> anyhow::Result<()> {
    secrets::use_desktop_store();
    assert!(std::env::var_os("THURN_HOME").is_some() && secrets::enabled());
    assert!(secrets::available());

    // Exercise the native backend with a fresh account, even for repeated builds.
    // Never enumerate or delete credentials belonging to any other account.
    const KINDS: [&str; 4] = ["password", "dav", "client_secret", "oauth-v2"];
    struct Remove(String);
    impl Drop for Remove {
        fn drop(&mut self) {
            for kind in KINDS {
                let _ = secrets::delete(kind, &self.0);
            }
        }
    }
    let account = Remove(format!("Thurn CI 日本語 {}", uuid::Uuid::new_v4()));
    let name = &account.0;
    for kind in KINDS {
        assert!(!secrets::contains(kind, name));
        secrets::set(kind, name, kind)?;
        assert!(secrets::contains(kind, name));
    }
    secrets::set("oauth-v2", name, "updated ü")?;
    assert_eq!(secrets::get("oauth-v2", name).as_deref(), Some("updated ü"));
    secrets::delete("oauth-v2", name)?;
    assert!(!secrets::contains("oauth-v2", name));
    for kind in ["password", "dav", "client_secret"] {
        assert_eq!(secrets::get(kind, name).as_deref(), Some(kind));
        secrets::delete(kind, name)?;
        assert!(!secrets::contains(kind, name));
    }
    Ok(())
}
